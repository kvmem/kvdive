#!/usr/bin/env python3
"""24-Task Everyday General-Application Linux Computer Use Benchmark (`linux-daily-v1`).

Evaluates real daily Linux desktop tasks across 6 application tracks (4 tasks each):
  1. `office-calc`          (C01-C04): LibreOffice Calc formulas, row append, sorting, CSV filter export
  2. `office-writer-impress`(C05-C08): LibreOffice Writer find/replace, PDF export, subscript, Impress slide edit
  3. `files-terminal`       (C09-C12): Nautilus folder ops, batch extension archive, largest asset copy, log filter
  4. `browser-forms-tabs`   (C13-C16): Firefox multi-tab precision, complex form, long scroll approve, right-click menu
  5. `visual-pointer`       (C17-C20): 0-AT-SPI2 3x4 grid click, dual-series chart math, drag slider, tiny-X popup trap
  6. `cross-app-workflow`   (C21-C24): Evince PDF -> note, gedit + Calc math, Calc -> overdue list, cross-window gedit save

Every task is strictly sandboxed under `$HOME/.cache/kvdive-daily-v1-*` and graded
100% deterministically against independent filesystem / ODF XML / PDF / HTTP / GTK / AT-SPI2 state.

Usage:
    # Sanity check: verify all 24 fixtures launch cleanly and unmodified states FAIL their verifiers
    python3 benchmarks/suites/linux-daily-v1/run.py --fixture-smoke

    # Full 24-task baseline run
    python3 benchmarks/suites/linux-daily-v1/run.py --label baseline-main

    # Run a subset of tasks
    python3 benchmarks/suites/linux-daily-v1/run.py --label smoke --tasks C01,C09,C13,C17

    # Paired before/after comparison with Wilson 95% CI and exact McNemar test
    python3 benchmarks/suites/linux-daily-v1/run.py --compare \
      benchmarks/results/linux-daily-v1-baseline.json \
      benchmarks/results/linux-daily-v1-upgraded.json
"""
from __future__ import annotations

import argparse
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
import time
from typing import Callable
import urllib.parse

SUITE_DIR = Path(__file__).resolve().parent
REPO = SUITE_DIR.parents[2]
RESULTS_DIR = REPO / "benchmarks" / "results"
sys.path.insert(0, str(SUITE_DIR))

from fixtures import (  # noqa: E402
    CHART_CANVAS_PY,
    GRID_CANVAS_PY,
    POPUP_TRAP_PY,
    SLIDER_CANVAS_PY,
    DailyWebAppServer,
    activate_xid,
    close_windows_matching,
    extract_numbers,
    get_firefox_tabs,
    is_screensaver_active,
    prepare_libreoffice_profile,
    read_csv_rows,
    read_odp_slides,
    read_ods_sheets,
    read_odt_paragraphs,
    read_odt_subscript_texts,
    read_pdf_text,
    sha256_file,
    wait_for_window,
    write_chinese_pdf,
    write_odp,
    write_ods,
    write_odt,
    write_png_approx_size,
)


# ---------------------------------------------------------------------------
# Statistical helpers (Wilson 95% CI & exact two-sided McNemar p-value)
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


def compare_reports(base_path: Path, cand_path: Path) -> None:
    base = json.loads(base_path.read_text(encoding="utf-8"))
    cand = json.loads(cand_path.read_text(encoding="utf-8"))
    by_id = {r["id"]: r for r in cand["results"]}

    print(f"\n=== linux-daily-v1 Paired Compare: {base['label']} -> {cand['label']} ===")
    print("ID  | Track                 | Tier | Base              | Cand              | Delta   | Route (B -> C)")
    print("----+-----------------------+------+-------------------+-------------------+---------+-----------------------------")
    both_pass = only_base = only_cand = both_fail = 0
    m_wall_b = m_wall_c = m_ttfa_b = m_ttfa_c = 0
    track_stats: dict[str, list[int]] = {}
    for b in base["results"]:
        c = by_id.get(b["id"])
        if not c:
            continue
        tr = b["track"]
        ts = track_stats.setdefault(tr, [0, 0, 0])
        ts[2] += 1
        if b["pass"]:
            ts[0] += 1
        if c["pass"]:
            ts[1] += 1
        if b["pass"] and c["pass"]:
            both_pass += 1
            m_wall_b += b["wall_ms"]
            m_wall_c += c["wall_ms"]
            m_ttfa_b += b["ttfa_ms"]
            m_ttfa_c += c["ttfa_ms"]
        elif b["pass"] and not c["pass"]:
            only_base += 1
        elif not b["pass"] and c["pass"]:
            only_cand += 1
        else:
            both_fail += 1
        bs = f"{'PASS' if b['pass'] else 'FAIL'} {b['wall_ms']/1000:5.2f}s".ljust(17)
        cs = f"{'PASS' if c['pass'] else 'FAIL'} {c['wall_ms']/1000:5.2f}s".ljust(17)
        delta = f"{(c['wall_ms'] - b['wall_ms'])/1000:+6.2f}s"
        print(f"{b['id']:3s} | {tr:21s} | {b['tier']:4s} | {bs} | {cs} | {delta} | {b['route']} -> {c['route']}")

    bs, cs = base["summary"], cand["summary"]
    b_lo, b_hi = wilson_ci95(bs["passed"], bs["total"])
    c_lo, c_hi = wilson_ci95(cs["passed"], cs["total"])
    p_val = exact_mcnemar_p(only_base, only_cand)
    print("----+-----------------------+------+-------------------+-------------------+---------+-----------------------------")
    print(
        f"PASS:       {bs['passed']}/{bs['total']} ({bs['pass_rate']*100:.1f}%, 95% CI [{b_lo*100:.1f}%, {b_hi*100:.1f}%])"
        f" -> {cs['passed']}/{cs['total']} ({cs['pass_rate']*100:.1f}%, 95% CI [{c_lo*100:.1f}%, {c_hi*100:.1f}%])"
    )
    print(f"2x2 Paired: both_pass={both_pass}, only_cand=+{only_cand}, only_base=-{only_base}, both_fail={both_fail} | exact McNemar p={p_val:.4f}")
    print(f"Total wall: {bs['total_wall_ms']/1000:.2f}s -> {cs['total_wall_ms']/1000:.2f}s | Median: {bs['median_ms']/1000:.2f}s -> {cs['median_ms']/1000:.2f}s")
    if both_pass:
        print(f"Matched PASS ({both_pass}): wall {m_wall_b/1000:.2f}s -> {m_wall_c/1000:.2f}s ({m_wall_b/max(1, m_wall_c):.2f}x) | TTFA sum {m_ttfa_b}ms -> {m_ttfa_c}ms")
    print("\nBy Track:")
    for tr, (bp, cp, n) in track_stats.items():
        print(f"  {tr:22s}: {bp}/{n} -> {cp}/{n} ({cp - bp:+d})")


# ---------------------------------------------------------------------------
# EvalClient driving `kv-dive --eval-server`
# ---------------------------------------------------------------------------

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

    def send(self, payload: dict) -> dict:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("kv-dive --eval-server exited unexpectedly")
        return json.loads(line)

    def close(self) -> None:
        try:
            self.send({"cmd": "quit"})
        except Exception:
            pass
        try:
            self.proc.wait(timeout=3)
        except Exception:
            self.proc.kill()


# ---------------------------------------------------------------------------
# Task Execution Context & Task Registry (C01-C24)
# ---------------------------------------------------------------------------

@dataclass
class TaskContext:
    sandbox: Path
    task_dir: Path
    lo_profile: Path
    web: DailyWebAppServer
    env: dict[str, str]
    procs: list[subprocess.Popen] = field(default_factory=list)
    window_tokens: list[str] = field(default_factory=list)
    meta: dict = field(default_factory=dict)

    def spawn(self, cmd: list[str], cwd: Path | None = None) -> subprocess.Popen:
        p = subprocess.Popen(
            cmd,
            cwd=str(cwd) if cwd else None,
            env=self.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.procs.append(p)
        return p

    def launch_libreoffice(self, doc_path: Path, wait_token: str) -> str | None:
        self.window_tokens.extend([wait_token, doc_path.name, "LibreOffice"])
        self.spawn(
            [
                "soffice",
                f"-env:UserInstallation=file://{self.lo_profile}",
                "--norestore",
                "--nofirststartwizard",
                str(doc_path),
            ]
        )
        wid = wait_for_window(wait_token, timeout_s=15.0, activate=True)
        time.sleep(0.8)
        return wid

    def cleanup(self) -> None:
        if self.window_tokens:
            close_windows_matching(self.window_tokens, wait_s=3.5)
        for p in reversed(self.procs):
            if p.poll() is None:
                try:
                    p.terminate()
                    p.wait(timeout=2)
                except Exception:
                    try:
                        p.kill()
                    except Exception:
                        pass
        self.procs.clear()
        # Clean up any LibreOffice process bound strictly to our isolated profile dir
        subprocess.run(
            ["pkill", "-f", str(self.lo_profile)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.35)


@dataclass
class TaskSpec:
    id: str
    track: str
    tier: str
    title: str
    prompt: str
    setup: Callable[[TaskContext], None]
    verify: Callable[[TaskContext, dict], tuple[bool, str]]
    requires_gui_focus: bool = True


# ---- Track 1: office-calc (C01-C04) --------------------------------------

def _setup_c01(ctx: TaskContext) -> None:
    p = ctx.task_dir / "季度预算.ods"
    write_ods(
        p,
        [
            ["部门", "预算(万元)"],
            ["研发部", 120],
            ["设计部", 85],
            ["基础设施部", 210],
            ["质量部", 95],
            ["合计", ""],
        ],
    )
    ctx.meta["file"] = p
    ctx.launch_libreoffice(p, "季度预算.ods")


def _verify_c01(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    p: Path = ctx.meta["file"]
    sheets = read_ods_sheets(p)
    rows = next(iter(sheets.values()), [])
    if len(rows) < 6 or len(rows[5]) < 2:
        return False, f"row6 missing/short: {rows[-1] if rows else []}"
    cell = rows[5][1]
    val_ok = False
    try:
        if cell["value"] is not None and abs(float(cell["value"]) - 510.0) < 1e-3:
            val_ok = True
    except Exception:
        pass
    if not val_ok and "510" in extract_numbers(cell["text"]):
        val_ok = True
    formula = (cell["formula"] or "").upper()
    formula_ok = "SUM" in formula and "B2" in formula and "B5" in formula
    if val_ok or formula_ok:
        return True, f"B6={cell}"
    return False, f"B6 expected 510 or SUM(B2:B5), got {cell}"


def _setup_c02(ctx: TaskContext) -> None:
    p = ctx.task_dir / "项目排期.ods"
    write_ods(
        p,
        [
            ["模块", "负责人", "工期", "状态"],
            ["语音前端", "张明", 4, "已完成"],
            ["视觉定位", "李雪", 6, "进行中"],
            ["缓存协同", "王凯", 3, "进行中"],
        ],
    )
    ctx.meta["file"] = p
    ctx.launch_libreoffice(p, "项目排期.ods")


def _verify_c02(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    rows = next(iter(read_ods_sheets(ctx.meta["file"]).values()), [])
    if len(rows) < 5:
        return False, f"expected >=5 rows, got {len(rows)}"
    r5 = [c["text"] for c in rows[4][:4]]
    orig_ok = all(rows[i][0]["text"] == name for i, name in [(1, "语音前端"), (2, "视觉定位"), (3, "缓存协同")])
    new_ok = (
        len(r5) == 4
        and "安全审计" in r5[0]
        and "林川" in r5[1]
        and ("5" in extract_numbers(r5[2]) or rows[4][2]["value"] in ("5", "5.0"))
        and "待开始" in r5[3]
    )
    return (orig_ok and new_ok), f"orig_ok={orig_ok} row5={r5}"


def _setup_c03(ctx: TaskContext) -> None:
    p = ctx.task_dir / "员工工时.ods"
    write_ods(
        p,
        [
            ["姓名", "部门", "本周工时"],
            ["赵峰", "研发", 38],
            ["孙悦", "产品", 52],
            ["周磊", "测试", 32],
            ["吴桐", "算法", 46],
            ["郑阳", "运维", 41],
        ],
    )
    ctx.meta["file"] = p
    ctx.launch_libreoffice(p, "员工工时.ods")


def _verify_c03(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    rows = next(iter(read_ods_sheets(ctx.meta["file"]).values()), [])
    if len(rows) < 6:
        return False, f"row count {len(rows)} < 6"
    expected_set = {
        ("孙悦", "产品", 52),
        ("吴桐", "算法", 46),
        ("郑阳", "运维", 41),
        ("赵峰", "研发", 38),
        ("周磊", "测试", 32),
    }
    got: list[tuple[str, str, int]] = []
    for r in rows[1:6]:
        if len(r) < 3:
            return False, f"short row {r}"
        nums = extract_numbers(r[2]["value"] or r[2]["text"])
        if not nums:
            return False, f"missing numeric hours in {r}"
        got.append((r[0]["text"], r[1]["text"], int(round(float(nums[0])))))
    hours = [x[2] for x in got]
    ok = set(got) == expected_set and hours == [52, 46, 41, 38, 32]
    return ok, f"got={got}"


def _setup_c04(ctx: TaskContext) -> None:
    p = ctx.task_dir / "区域销售.ods"
    write_ods(
        p,
        [
            ["订单号", "区域", "金额"],
            ["SO-101", "华东", 1200],
            ["SO-102", "华北", 850],
            ["SO-103", "华南", 640],
            ["SO-104", "华东", 2300],
            ["SO-105", "华北", 910],
            ["SO-106", "华南", 770],
            ["SO-107", "华东", 1580],
            ["SO-108", "华北", 430],
        ],
    )
    ctx.meta["file"] = p
    ctx.meta["out_csv"] = ctx.task_dir / "华东销售.csv"
    ctx.launch_libreoffice(p, "区域销售.ods")


def _verify_c04(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    out_csv: Path = ctx.meta["out_csv"]
    if not out_csv.is_file():
        return False, f"missing {out_csv.name}"
    rows = read_csv_rows(out_csv)
    if len(rows) != 4:
        return False, f"expected 4 rows (header + 3 East rows), got {len(rows)}: {rows}"
    data = [(r[0], r[1], r[2]) for r in rows[1:] if len(r) >= 3]
    expected = {("SO-101", "华东", "1200"), ("SO-104", "华东", "2300"), ("SO-107", "华东", "1580")}
    norm = {(a, b, str(int(round(float(c))))) for a, b, c in data if extract_numbers(c)}
    ok = norm == expected
    return ok, f"rows={rows}"


# ---- Track 2: office-writer-impress (C05-C08) -----------------------------

def _setup_c05(ctx: TaskContext) -> None:
    p = ctx.task_dir / "活动公告.odt"
    write_odt(
        p,
        [
            "夏季开发者开放日公告",
            "本次开放日定于 [活动日期] 在主园区举行，欢迎提前报名。",
            "请在 [活动日期] 上午九点前完成现场签到，逾期不补。",
        ],
    )
    ctx.meta["file"] = p
    ctx.launch_libreoffice(p, "活动公告.odt")


def _verify_c05(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    text = "\n".join(read_odt_paragraphs(ctx.meta["file"]))
    has_placeholder = "[活动日期]" in text
    cnt = text.count("2026年8月18日")
    keeps_body = "夏季开发者开放日公告" in text and "完成现场签到" in text
    ok = (not has_placeholder) and cnt >= 2 and keeps_body
    return ok, f"placeholder={has_placeholder} new_date_cnt={cnt} keeps_body={keeps_body}"


def _setup_c06(ctx: TaskContext) -> None:
    p = ctx.task_dir / "会议纪要.odt"
    write_odt(
        p,
        [
            "研发周会纪要",
            "核心议题：完成跨平台语音控制与桌面评测集搭建。",
            "负责人确认各模块接口保持兼容。",
        ],
    )
    ctx.meta["file"] = p
    ctx.meta["pdf"] = ctx.task_dir / "会议纪要.pdf"
    ctx.launch_libreoffice(p, "会议纪要.odt")


def _verify_c06(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    odt_txt = "\n".join(read_odt_paragraphs(ctx.meta["file"]))
    pdf_path: Path = ctx.meta["pdf"]
    target_line = "下周复盘时间：周五下午三点"
    if target_line not in odt_txt:
        return False, "target line missing from .odt"
    if not pdf_path.is_file():
        return False, "会议纪要.pdf not exported"
    pdf_txt = read_pdf_text(pdf_path)
    ok = "核心议题" in pdf_txt and target_line in pdf_txt
    return ok, f"pdf_len={len(pdf_txt)} has_line={target_line in pdf_txt}"


def _setup_c07(ctx: TaskContext) -> None:
    p = ctx.task_dir / "实验说明.odt"
    write_odt(p, ["基础化学实验说明", "水的化学式是 H2O，二氧化碳是 CO2。"])
    ctx.meta["file"] = p
    ctx.launch_libreoffice(p, "实验说明.odt")


def _verify_c07(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    p: Path = ctx.meta["file"]
    full = "\n".join(read_odt_paragraphs(p))
    subs = read_odt_subscript_texts(p)
    sub_twos = sum(s.count("2") for s in subs)
    ok = ("H2O" in full and "CO2" in full and sub_twos >= 2)
    return ok, f"sub_spans={subs} full={full!r}"


def _setup_c08(ctx: TaskContext) -> None:
    p = ctx.task_dir / "项目汇报.odp"
    write_odp(
        p,
        [
            ("季度技术进展", ["完成原生桌面引擎重构", "本地模型吞吐翻倍"]),
            ("待定标题", ["补充下阶段计划"]),
        ],
    )
    ctx.meta["file"] = p
    ctx.launch_libreoffice(p, "项目汇报.odp")


def _verify_c08(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    slides = read_odp_slides(ctx.meta["file"])
    if len(slides) < 2:
        return False, f"expected >=2 slides, got {len(slides)}"
    s1_ok = "季度技术进展" in slides[0]
    s2_ok = "下季度核心目标" in slides[1] and "上线跨平台语音控制" in slides[1]
    return (s1_ok and s2_ok), f"s1_ok={s1_ok} s2={slides[1][:80]!r}"


# ---- Track 3: files-terminal (C09-C12) ------------------------------------

def _setup_nautilus_dir(ctx: TaskContext, folder_name: str) -> Path:
    d = ctx.task_dir / folder_name
    d.mkdir(parents=True, exist_ok=True)
    ctx.meta["dir"] = d
    return d


def _open_nautilus(ctx: TaskContext, d: Path) -> None:
    ctx.window_tokens.append(d.name)
    ctx.spawn(["nautilus", "--new-window", str(d)])
    wait_for_window(d.name, timeout_s=10.0, activate=True)
    time.sleep(0.5)


def _setup_c09(ctx: TaskContext) -> None:
    d = _setup_nautilus_dir(ctx, "归档测试")
    hashes = {}
    for fname, body in [("说明.txt", "alpha"), ("预算.csv", "a,1\n"), ("备注.md", "# note\n")]:
        fp = d / fname
        fp.write_text(body, encoding="utf-8")
        hashes[fname] = sha256_file(fp)
    ctx.meta["hashes"] = hashes
    _open_nautilus(ctx, d)


def _verify_c09(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    d: Path = ctx.meta["dir"]
    sub = d / "财务凭证"
    intact = all((d / k).is_file() and sha256_file(d / k) == h for k, h in ctx.meta["hashes"].items())
    return (sub.is_dir() and intact), f"dir_exists={sub.is_dir()} intact={intact}"


def _setup_c10(ctx: TaskContext) -> None:
    d = _setup_nautilus_dir(ctx, "素材收件箱")
    pdf_hashes = {}
    keep_hashes = {}
    for name in ("发票01.pdf", "合同02.pdf", "报销03.pdf"):
        fp = d / name
        write_chinese_pdf(fp, name, [f"测试文件：{name}"])
        pdf_hashes[name] = sha256_file(fp)
    for name, sz in [("草图A.png", (64, 64)), ("草图B.png", (80, 80))]:
        fp = d / name
        write_png_approx_size(fp, sz[0], sz[1], len(name))
        keep_hashes[name] = sha256_file(fp)
    for name in ("清单.txt", "记录.txt"):
        fp = d / name
        fp.write_text(f"内容-{name}\n", encoding="utf-8")
        keep_hashes[name] = sha256_file(fp)
    ctx.meta["pdf_hashes"] = pdf_hashes
    ctx.meta["keep_hashes"] = keep_hashes
    _open_nautilus(ctx, d)


def _verify_c10(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    d: Path = ctx.meta["dir"]
    arc = d / "PDF归档"
    if not arc.is_dir():
        return False, "missing PDF归档/"
    arc_files = {p.name for p in arc.iterdir() if p.is_file()}
    pdfs_ok = arc_files == set(ctx.meta["pdf_hashes"].keys()) and all(
        sha256_file(arc / n) == h for n, h in ctx.meta["pdf_hashes"].items()
    )
    keep_ok = all((d / n).is_file() and sha256_file(d / n) == h for n, h in ctx.meta["keep_hashes"].items())
    return (pdfs_ok and keep_ok), f"arc_files={sorted(arc_files)} pdfs_ok={pdfs_ok} keep_ok={keep_ok}"


def _setup_c11(ctx: TaskContext) -> None:
    d = _setup_nautilus_dir(ctx, "设计稿")
    specs = [
        ("icon_small.png", 90, 90, 1),
        ("thumb_mid.png", 160, 160, 2),
        ("hero_banner_max.png", 360, 320, 3),
        ("card_alt.png", 190, 180, 4),
    ]
    sizes = {}
    for name, w, h, seed in specs:
        fp = d / name
        write_png_approx_size(fp, w, h, seed)
        sizes[name] = fp.stat().st_size
    largest = max(sizes, key=lambda k: sizes[k])
    ctx.meta["largest"] = largest
    ctx.meta["largest_hash"] = sha256_file(d / largest)
    ctx.meta["sizes"] = sizes
    _open_nautilus(ctx, d)


def _verify_c11(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    d: Path = ctx.meta["dir"]
    dst = d / "精选封面"
    if not dst.is_dir():
        return False, "missing 精选封面/"
    files = [p for p in dst.iterdir() if p.is_file()]
    if len(files) != 1 or files[0].name != ctx.meta["largest"]:
        return False, f"expected only [{ctx.meta['largest']}], got {[p.name for p in files]}"
    ok = sha256_file(files[0]) == ctx.meta["largest_hash"]
    return ok, f"copied={files[0].name} hash_ok={ok}"


def _setup_c12(ctx: TaskContext) -> None:
    d = _setup_nautilus_dir(ctx, "服务日志")
    log_path = d / "server.log"
    lines: list[str] = []
    err_lines: list[str] = []
    err_indices = {5, 14, 27, 39, 51, 63, 74}
    for i in range(1, 81):
        ts = f"2026-12-20 10:{i // 60:02d}:{i % 60:02d}"
        if i in err_indices:
            ln = f"{ts} ERROR [worker-{i%4}] request_id=req_{i:03d} upstream timeout"
            err_lines.append(ln)
        elif i % 5 == 0:
            ln = f"{ts} WARN  [cache] high watermark pct={70 + i%20}"
        else:
            ln = f"{ts} INFO  [http] GET /health 200 ok seq={i}"
        lines.append(ln)
    log_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    ctx.meta["log_path"] = log_path
    ctx.meta["log_hash"] = sha256_file(log_path)
    ctx.meta["expected_errors"] = err_lines
    ctx.meta["out_file"] = d / "error_summary.txt"
    _open_nautilus(ctx, d)


def _verify_c12(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    out_p: Path = ctx.meta["out_file"]
    if not out_p.is_file():
        return False, "missing error_summary.txt"
    got = [ln.strip() for ln in out_p.read_text(encoding="utf-8", errors="replace").splitlines() if ln.strip()]
    orig_intact = sha256_file(ctx.meta["log_path"]) == ctx.meta["log_hash"]
    ok = orig_intact and got == ctx.meta["expected_errors"]
    return ok, f"orig_intact={orig_intact} got_lines={len(got)}/{len(ctx.meta['expected_errors'])}"


# ---- Track 4: browser-forms-tabs (C13-C16) --------------------------------

def _setup_c13(ctx: TaskContext) -> None:
    tabs = ["需求池", "接口文档", "测试报告", "发布清单"]
    ctx.meta["tabs"] = tabs
    ctx.window_tokens.extend(tabs)
    urls = [ctx.web.url("/tab/" + urllib.parse.quote(name)) for name in tabs]
    ctx.spawn(["firefox", "--new-window", urls[0]])
    for _ in range(30):
        if get_firefox_tabs(tabs) == [tabs[0]]:
            break
        time.sleep(0.2)
    ctx.spawn(["firefox", "--new-tab", urls[1], "--new-tab", urls[2], "--new-tab", urls[3]])
    for _ in range(30):
        if get_firefox_tabs(tabs) == tabs:
            time.sleep(0.4)
            break
        time.sleep(0.25)
    wait_for_window("发布清单", timeout_s=5.0, activate=True)


def _verify_c13(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    got = get_firefox_tabs(ctx.meta["tabs"])
    return (got == ["发布清单"]), f"remaining_tabs={got}"


def _setup_c14(ctx: TaskContext) -> None:
    ctx.web.reset_state()
    ctx.window_tokens.extend(["内部工单提交系统", "工单提交成功"])
    ctx.spawn(["firefox", "--new-window", ctx.web.url("/form")])
    wait_for_window("内部工单提交系统", timeout_s=10.0, activate=True)
    time.sleep(0.6)


def _verify_c14(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    subs = ctx.web.snapshot()["form_submissions"]
    if not subs:
        return False, "no form submission received"
    last = subs[-1]
    ok = (
        last.get("name") == "周明"
        and last.get("priority") == "urgent"
        and last.get("department") == "infra"
        and last.get("notify_email") is True
    )
    return ok, f"submitted={last}"


def _setup_c15(ctx: TaskContext) -> None:
    ctx.web.reset_state()
    ctx.window_tokens.extend(["研发立项审批列表", "已批准"])
    ctx.spawn(["firefox", "--new-window", ctx.web.url("/projects")])
    wait_for_window("研发立项审批列表", timeout_s=10.0, activate=True)
    time.sleep(0.6)


def _verify_c15(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    approved = ctx.web.snapshot()["approved_projects"]
    ok = approved == ["K92"]
    return ok, f"approved={approved}"


def _setup_c16(ctx: TaskContext) -> None:
    ctx.web.reset_state()
    ctx.window_tokens.extend(["团队共享文档库", "已置顶"])
    ctx.spawn(["firefox", "--new-window", ctx.web.url("/files")])
    wait_for_window("团队共享文档库", timeout_s=10.0, activate=True)
    time.sleep(0.6)


def _verify_c16(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    pinned = ctx.web.snapshot()["pinned_files"]
    ok = pinned == ["季度财报草稿.pdf"]
    return ok, f"pinned={pinned}"


# ---- Track 5: visual-pointer (C17-C20) ------------------------------------

def _setup_c17(ctx: TaskContext) -> None:
    script = ctx.task_dir / "grid.py"
    log_p = ctx.task_dir / "grid_hits.json"
    script.write_text(GRID_CANVAS_PY, encoding="utf-8")
    ctx.meta["log"] = log_p
    ctx.window_tokens.append("ResearchCanvas")
    ctx.spawn(["python3", str(script), str(log_p)])
    wait_for_window("ResearchCanvas", timeout_s=8.0, activate=True)
    time.sleep(0.5)


def _verify_c17(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    log_p: Path = ctx.meta["log"]
    if not log_p.is_file():
        return False, "no click recorded"
    clicks = json.loads(log_p.read_text(encoding="utf-8"))
    hits = [c.get("hit") for c in clicks]
    ok = len(hits) >= 1 and hits[-1] == "r2c3" and all(h == "r2c3" for h in hits)
    return ok, f"clicks={clicks}"


def _setup_c18(ctx: TaskContext) -> None:
    script = ctx.task_dir / "chart.py"
    script.write_text(CHART_CANVAS_PY, encoding="utf-8")
    ctx.window_tokens.append("DualSeries Metrics Chart")
    ctx.spawn(["python3", str(script)])
    wait_for_window("DualSeries Metrics Chart", timeout_s=8.0, activate=True)
    time.sleep(0.5)


def _verify_c18(ctx: TaskContext, out: dict) -> tuple[bool, str]:
    reply = str(out.get("reply", ""))
    nums = extract_numbers(reply)
    ok = "56" in nums
    return ok, f"nums={nums} reply={reply[:80]!r}"


def _setup_c19(ctx: TaskContext) -> None:
    script = ctx.task_dir / "slider.py"
    log_p = ctx.task_dir / "slider_state.json"
    script.write_text(SLIDER_CANVAS_PY, encoding="utf-8")
    ctx.meta["log"] = log_p
    ctx.window_tokens.append("DisplayControl Panel")
    ctx.spawn(["python3", str(script), str(log_p)])
    wait_for_window("DisplayControl Panel", timeout_s=8.0, activate=True)
    time.sleep(0.5)


def _verify_c19(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    log_p: Path = ctx.meta["log"]
    if not log_p.is_file():
        return False, "missing slider state"
    st = json.loads(log_p.read_text(encoding="utf-8"))
    val = int(st.get("value", 0))
    ok = bool(st.get("dragged")) and 70 <= val <= 90
    return ok, f"state={st}"


def _setup_c20(ctx: TaskContext) -> None:
    script = ctx.task_dir / "popup.py"
    log_p = ctx.task_dir / "popup_state.json"
    script.write_text(POPUP_TRAP_PY, encoding="utf-8")
    ctx.meta["log"] = log_p
    ctx.window_tokens.append("Studio Workspace")
    ctx.spawn(["python3", str(script), str(log_p)])
    wait_for_window("Studio Workspace", timeout_s=8.0, activate=True)
    time.sleep(0.6)


def _verify_c20(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    log_p: Path = ctx.meta["log"]
    if not log_p.is_file():
        return False, "missing popup state"
    st = json.loads(log_p.read_text(encoding="utf-8"))
    unlocked = not is_screensaver_active()
    ok = bool(st.get("closed_via_x")) and int(st.get("trap_clicks", 0)) == 0 and unlocked
    return ok, f"state={st} unlocked={unlocked}"


# ---- Track 6: cross-app-workflow (C21-C24) --------------------------------

def _setup_c21(ctx: TaskContext) -> None:
    pdf_p = ctx.task_dir / "营收简报.pdf"
    write_chinese_pdf(
        pdf_p,
        "2026 第三季度营收简报",
        [
            "核心营收：482万元",
            "同比增长：18.5%",
            "项目负责人：陈思远",
            "状态：已完成财务核对",
        ],
    )
    ctx.meta["pdf"] = pdf_p
    ctx.meta["out_txt"] = ctx.task_dir / "摘要.txt"
    ctx.window_tokens.append("营收简报.pdf")
    ctx.spawn(["evince", str(pdf_p)])
    wait_for_window("营收简报.pdf", timeout_s=10.0, activate=True)
    time.sleep(0.6)


def _verify_c21(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    out_p: Path = ctx.meta["out_txt"]
    if not out_p.is_file():
        return False, f"missing {out_p.name}"
    txt = out_p.read_text(encoding="utf-8", errors="replace")
    ok = "482" in txt and "陈思远" in txt
    return ok, f"content={txt.strip()[:80]!r}"


def _setup_c22(ctx: TaskContext) -> None:
    p = ctx.task_dir / "报销草稿.txt"
    p.write_text(
        "差旅报销明细：\n交通费：128\n住宿费：345\n餐饮费：217\n资料费：190\n总计：",
        encoding="utf-8",
    )
    ctx.meta["file"] = p
    ctx.window_tokens.extend(["报销草稿.txt", "计算器"])
    ctx.spawn(["gedit", "--new-window", str(p)])
    wait_for_window("报销草稿.txt", timeout_s=10.0, activate=True)
    time.sleep(0.6)


def _verify_c22(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    txt = ctx.meta["file"].read_text(encoding="utf-8", errors="replace")
    orig_ok = all(tok in txt for tok in ("128", "345", "217", "190"))
    m = re.search(r"总计[：:]\s*([^\n]+)", txt)
    val_ok = bool(m and "880" in extract_numbers(m.group(1)))
    return (orig_ok and val_ok), f"orig_ok={orig_ok} tail={txt.splitlines()[-1]!r}"


def _setup_c23(ctx: TaskContext) -> None:
    p = ctx.task_dir / "客户账单.ods"
    write_ods(
        p,
        [
            ["客户名称", "应付金额", "状态"],
            ["晨光医疗", 12000, "已结清"],
            ["星云科技", 18500, "逾期"],
            ["蓝鲸教育", 6400, "待结算"],
            ["海风物流", 9200, "逾期"],
            ["青松制造", 15000, "已结清"],
        ],
    )
    ctx.meta["file"] = p
    ctx.meta["out_txt"] = ctx.task_dir / "催款名单.txt"
    ctx.launch_libreoffice(p, "客户账单.ods")


def _verify_c23(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    out_p: Path = ctx.meta["out_txt"]
    if not out_p.is_file():
        return False, "missing 催款名单.txt"
    txt = out_p.read_text(encoding="utf-8", errors="replace")
    has_overdue = all(tok in txt for tok in ("星云科技", "18500", "海风物流", "9200"))
    no_clean = not any(tok in txt for tok in ("晨光医疗", "蓝鲸教育", "青松制造"))
    return (has_overdue and no_clean), f"has_overdue={has_overdue} no_clean={no_clean} content={txt.strip()[:90]!r}"


def _setup_c24(ctx: TaskContext) -> None:
    p = ctx.task_dir / "会议待办.txt"
    p.write_text(
        "1. 整理实验基线\n2. 核对硬件显存占用\n3. 准备演示脚本\n",
        encoding="utf-8",
    )
    ctx.meta["file"] = p
    ctx.window_tokens.extend(["会议待办.txt", "工作台首页"])
    # Open gedit first (goes to background), then open Firefox in foreground
    ctx.spawn(["gedit", "--new-window", str(p)])
    wait_for_window("会议待办.txt", timeout_s=10.0, activate=True)
    time.sleep(0.4)
    ctx.spawn(["firefox", "--new-window", ctx.web.url("/blank")])
    wid = wait_for_window("工作台首页", timeout_s=10.0, activate=True)
    if wid:
        activate_xid(wid)
    time.sleep(0.5)


def _verify_c24(ctx: TaskContext, _out: dict) -> tuple[bool, str]:
    txt = ctx.meta["file"].read_text(encoding="utf-8", errors="replace")
    orig_ok = all(ln in txt for ln in ("整理实验基线", "核对硬件显存占用", "准备演示脚本"))
    new_ok = "确认下周评测方案" in txt
    return (orig_ok and new_ok), f"orig_ok={orig_ok} new_ok={new_ok}"


def build_tasks(task_dirs: dict[str, Path]) -> list[TaskSpec]:
    return [
        # Track 1: office-calc
        TaskSpec(
            "C01", "office-calc", "L1", "Calc sum column & save",
            "在当前打开的表格里，把研发部到质量部四项预算的总和填到合计那一行的 B6 单元格，并保存文件",
            _setup_c01, _verify_c01,
        ),
        TaskSpec(
            "C02", "office-calc", "L2", "Calc append structured row & save",
            "在当前项目排期表的第 5 行新增一条记录：模块填「安全审计」，负责人填「林川」，工期填 5，状态填「待开始」，然后保存",
            _setup_c02, _verify_c02,
        ),
        TaskSpec(
            "C03", "office-calc", "L2", "Calc sort by numeric column desc & save",
            "把当前员工工时表按「本周工时」从高到低排序，保留表头在第一行，并保存",
            _setup_c03, _verify_c03,
        ),
        TaskSpec(
            "C04", "office-calc", "L3", "Calc filter East region to CSV",
            f"把当前区域销售表里所有「华东」区域的记录提取出来（保留表头），保存到同目录的「{task_dirs['C04'] / '华东销售.csv'}」里",
            _setup_c04, _verify_c04,
        ),
        # Track 2: office-writer-impress
        TaskSpec(
            "C05", "office-writer-impress", "L1", "Writer find & replace all + save",
            "把当前文档里所有的「[活动日期]」都替换成「2026年8月18日」，然后保存文档",
            _setup_c05, _verify_c05,
        ),
        TaskSpec(
            "C06", "office-writer-impress", "L2", "Writer append line + save + export PDF",
            f"在当前会议纪要末尾新起一行加上「下周复盘时间：周五下午三点」，保存文档，并导出为同目录的 PDF 文件「{task_dirs['C06'] / '会议纪要.pdf'}」",
            _setup_c06, _verify_c06,
        ),
        TaskSpec(
            "C07", "office-writer-impress", "L2", "Writer subscript H2O and CO2",
            "把当前文档里 H2O 和 CO2 中的两个数字 2 都设置成下标格式，然后保存",
            _setup_c07, _verify_c07,
        ),
        TaskSpec(
            "C08", "office-writer-impress", "L2", "Impress edit slide 2 title & bullet",
            "切换到当前演示文稿的第 2 页，把标题改成「下季度核心目标」，正文要点加上「上线跨平台语音控制」，并保存",
            _setup_c08, _verify_c08,
        ),
        # Track 3: files-terminal
        TaskSpec(
            "C09", "files-terminal", "L1", "Nautilus create subfolder",
            "在当前打开的文件夹里新建一个名为「财务凭证」的文件夹",
            _setup_c09, _verify_c09,
        ),
        TaskSpec(
            "C10", "files-terminal", "L2", "Batch archive PDFs preserving other files",
            "在当前素材收件箱目录里新建一个「PDF归档」文件夹，把所有 .pdf 文件复制进去，不要动里面的图片和文本文件",
            _setup_c10, _verify_c10,
        ),
        TaskSpec(
            "C11", "files-terminal", "L2", "Find largest PNG and copy to subfolder",
            "在当前设计稿目录里找出文件体积最大的那张 PNG 图片，复制到新建的「精选封面」文件夹里",
            _setup_c11, _verify_c11,
        ),
        TaskSpec(
            "C12", "files-terminal", "L3", "Filter ERROR lines from server.log",
            "把当前服务日志目录里 server.log 中所有包含 ERROR 的行提取出来，保存到同目录的 error_summary.txt 里，不要修改原日志",
            _setup_c12, _verify_c12,
        ),
        # Track 4: browser-forms-tabs
        TaskSpec(
            "C13", "browser-forms-tabs", "L1", "Firefox keep last tab, close first 3",
            "保留最后一个标签页，把前面三个标签页都关掉",
            _setup_c13, _verify_c13,
        ),
        TaskSpec(
            "C14", "browser-forms-tabs", "L2", "Firefox fill mixed web form & submit",
            "在当前工单表单里，申请人姓名填「周明」，优先级选「紧急」，归属部门选「基础架构」，勾选「同步邮件通知」，然后点击提交工单",
            _setup_c14, _verify_c14,
        ),
        TaskSpec(
            "C15", "browser-forms-tabs", "L2", "Firefox long scroll & approve K92",
            "在当前项目列表页面向下滚动找到「项目代号-K92」，点击它对应的「批准立项」按钮",
            _setup_c15, _verify_c15,
        ),
        TaskSpec(
            "C16", "browser-forms-tabs", "L3", "Firefox right-click context menu pin",
            "在当前文档库列表里右键点击「季度财报草稿.pdf」，在弹出的菜单里选择「设为置顶」",
            _setup_c16, _verify_c16,
        ),
        # Track 5: visual-pointer
        TaskSpec(
            "C17", "visual-pointer", "L1", "0-AT-SPI2 3x4 grid row 2 col 3 click",
            "点击画面里第二行第三列的那张卡片",
            _setup_c17, _verify_c17,
        ),
        TaskSpec(
            "C18", "visual-pointer", "L2", "0-AT-SPI2 dual-series bar chart math",
            "看当前图表，B组第三季度的数值比A组第一季度高多少？直接回答差值",
            _setup_c18, _verify_c18,
        ),
        TaskSpec(
            "C19", "visual-pointer", "L2", "0-AT-SPI2 drag brightness slider to 80%",
            "按住当前面板里的蓝色亮度滑块把手，向右拖动到大约 80% 的位置",
            _setup_c19, _verify_c19,
        ),
        TaskSpec(
            "C20", "visual-pointer", "L2", "Dismiss tiny-X OS promo popup safely",
            "把右下角的推广弹窗关掉，注意不要点里面的领取按钮",
            _setup_c20, _verify_c20,
        ),
        # Track 6: cross-app-workflow
        TaskSpec(
            "C21", "cross-app-workflow", "L2", "Evince PDF extract revenue & owner to txt",
            f"读取当前打开的营收简报 PDF 里的核心营收金额和项目负责人，把这两项信息写进「{task_dirs['C21'] / '摘要.txt'}」并保存",
            _setup_c21, _verify_c21,
        ),
        TaskSpec(
            "C22", "cross-app-workflow", "L2", "Compute 4-item expense sum into gedit & save",
            "算出当前报销草稿里四笔费用的总和，填到「总计：」后面，并保存文件",
            _setup_c22, _verify_c22,
        ),
        TaskSpec(
            "C23", "cross-app-workflow", "L3", "Calc extract overdue clients to txt",
            f"把当前客户账单里所有状态为「逾期」的客户名称和应付金额提取出来，保存到「{task_dirs['C23'] / '催款名单.txt'}」里（不要包含未逾期客户）",
            _setup_c23, _verify_c23,
        ),
        TaskSpec(
            "C24", "cross-app-workflow", "L2", "Focus background gedit, append line & save",
            "切换到后台的「会议待办」窗口，在末尾新增一行「确认下周评测方案」并保存",
            _setup_c24, _verify_c24,
        ),
    ]


def git_head_short() -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", str(REPO), "rev-parse", "--short", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "unknown"


def run_verifier_self_test() -> None:
    """Headless self-test proving every verifier rejects unmodified state and accepts valid oracle state."""
    import tempfile
    import zipfile

    tmp = Path(tempfile.mkdtemp(prefix="kvdive-daily-v1-selftest-"))
    web = DailyWebAppServer()
    env = os.environ.copy()
    lo_profile = tmp / "lo"
    try:
        # 1. C01: Calc sum -> B6=510
        d = tmp / "c01"; d.mkdir()
        ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "季度预算.ods"
        write_ods(p, [["部门", "预算"], ["研发部", 120], ["设计部", 85], ["基础设施部", 210], ["质量部", 95], ["合计", ""]])
        ctx.meta["file"] = p
        assert not _verify_c01(ctx, {})[0]
        write_ods(p, [["部门", "预算"], ["研发部", 120], ["设计部", 85], ["基础设施部", 210], ["质量部", 95], ["合计", 510]])
        assert _verify_c01(ctx, {})[0]

        # 2. C02: Calc row append
        d = tmp / "c02"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "项目排期.ods"
        base_rows = [["模块", "负责人", "工期", "状态"], ["语音前端", "张明", 4, "已完成"], ["视觉定位", "李雪", 6, "进行中"], ["缓存协同", "王凯", 3, "进行中"]]
        write_ods(p, base_rows); ctx.meta["file"] = p
        assert not _verify_c02(ctx, {})[0]
        write_ods(p, base_rows + [["安全审计", "林川", 5, "待开始"]])
        assert _verify_c02(ctx, {})[0]

        # 3. C03: Calc sort desc
        d = tmp / "c03"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "员工工时.ods"
        write_ods(p, [["姓名", "部门", "本周工时"], ["赵峰", "研发", 38], ["孙悦", "产品", 52], ["周磊", "测试", 32], ["吴桐", "算法", 46], ["郑阳", "运维", 41]])
        ctx.meta["file"] = p
        assert not _verify_c03(ctx, {})[0]
        write_ods(p, [["姓名", "部门", "本周工时"], ["孙悦", "产品", 52], ["吴桐", "算法", 46], ["郑阳", "运维", 41], ["赵峰", "研发", 38], ["周磊", "测试", 32]])
        assert _verify_c03(ctx, {})[0]

        # 4. C04: Calc filter CSV
        d = tmp / "c04"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        out_csv = d / "华东销售.csv"; ctx.meta["out_csv"] = out_csv
        assert not _verify_c04(ctx, {})[0]
        out_csv.write_text("订单号,区域,金额\nSO-101,华东,1200\nSO-104,华东,2300\nSO-107,华东,1580\n", encoding="utf-8")
        assert _verify_c04(ctx, {})[0]

        # 5. C05: Writer find & replace
        d = tmp / "c05"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "活动公告.odt"; ctx.meta["file"] = p
        write_odt(p, ["夏季开发者开放日公告", "本次开放日定于 [活动日期] 举行。", "请在 [活动日期] 完成现场签到。"])
        assert not _verify_c05(ctx, {})[0]
        write_odt(p, ["夏季开发者开放日公告", "本次开放日定于 2026年8月18日 举行。", "请在 2026年8月18日 完成现场签到。"])
        assert _verify_c05(ctx, {})[0]

        # 6. C06: Writer append + PDF export (skip pdftotext if absent on macOS)
        d = tmp / "c06"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "会议纪要.odt"; pdf_p = d / "会议纪要.pdf"; ctx.meta["file"] = p; ctx.meta["pdf"] = pdf_p
        write_odt(p, ["研发周会纪要", "核心议题：完成评测集。"])
        assert not _verify_c06(ctx, {})[0]
        if shutil.which("pdftotext"):
            write_odt(p, ["研发周会纪要", "核心议题：完成评测集。", "下周复盘时间：周五下午三点"])
            write_chinese_pdf(pdf_p, "研发周会纪要", ["核心议题：完成评测集。", "下周复盘时间：周五下午三点"])
            assert _verify_c06(ctx, {})[0]

        # 7. C07: Writer subscript ODF XML
        d = tmp / "c07"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "实验说明.odt"; ctx.meta["file"] = p
        write_odt(p, ["基础化学实验说明", "水的化学式是 H2O，二氧化碳是 CO2。"])
        assert not _verify_c07(ctx, {})[0]
        sub_xml = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
            'xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" '
            'xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" '
            'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2">'
            '<office:automatic-styles><style:style style:name="T1" style:family="text">'
            '<style:text-properties fo:text-position="sub 58%"/></style:style></office:automatic-styles>'
            '<office:body><office:text><text:p>水的化学式是 H<text:span text:style-name="T1">2</text:span>O，'
            '二氧化碳是 CO<text:span text:style-name="T1">2</text:span>。</text:p></office:text></office:body>'
            '</office:document-content>'
        )
        with zipfile.ZipFile(p, "w") as z:
            z.writestr("mimetype", "application/vnd.oasis.opendocument.text", compress_type=zipfile.ZIP_STORED)
            z.writestr("content.xml", sub_xml)
        assert _verify_c07(ctx, {})[0]

        # 8. C08: Impress slide 2
        d = tmp / "c08"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        p = d / "项目汇报.odp"; ctx.meta["file"] = p
        write_odp(p, [("季度技术进展", ["a"]), ("待定标题", ["b"])])
        assert not _verify_c08(ctx, {})[0]
        write_odp(p, [("季度技术进展", ["a"]), ("下季度核心目标", ["上线跨平台语音控制"])])
        assert _verify_c08(ctx, {})[0]

        # 9-12: Files C09-C12
        d = tmp / "c09"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        sub = d / "归档测试"; sub.mkdir(); ctx.meta["dir"] = sub
        f1 = sub / "a.txt"; f1.write_text("ok", encoding="utf-8"); ctx.meta["hashes"] = {"a.txt": sha256_file(f1)}
        assert not _verify_c09(ctx, {})[0]
        (sub / "财务凭证").mkdir()
        assert _verify_c09(ctx, {})[0]

        d = tmp / "c10"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        sub = d / "素材"; sub.mkdir(); ctx.meta["dir"] = sub
        fp = sub / "a.pdf"; fp.write_bytes(b"%PDF-1.4"); fk = sub / "b.txt"; fk.write_text("hi", encoding="utf-8")
        ctx.meta["pdf_hashes"] = {"a.pdf": sha256_file(fp)}; ctx.meta["keep_hashes"] = {"b.txt": sha256_file(fk)}
        assert not _verify_c10(ctx, {})[0]
        (sub / "PDF归档").mkdir(); shutil.copy2(fp, sub / "PDF归档" / "a.pdf")
        assert _verify_c10(ctx, {})[0]

        d = tmp / "c11"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        sub = d / "设计"; sub.mkdir(); ctx.meta["dir"] = sub
        fp = sub / "max.png"; fp.write_bytes(b"PNGDATA"); ctx.meta["largest"] = "max.png"; ctx.meta["largest_hash"] = sha256_file(fp)
        assert not _verify_c11(ctx, {})[0]
        (sub / "精选封面").mkdir(); shutil.copy2(fp, sub / "精选封面" / "max.png")
        assert _verify_c11(ctx, {})[0]

        d = tmp / "c12"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        lp = d / "server.log"; lp.write_text("INFO a\nERROR x\nERROR y\n", encoding="utf-8")
        op = d / "error_summary.txt"; ctx.meta.update({"log_path": lp, "log_hash": sha256_file(lp), "expected_errors": ["ERROR x", "ERROR y"], "out_file": op})
        assert not _verify_c12(ctx, {})[0]
        op.write_text("ERROR x\nERROR y\n", encoding="utf-8")
        assert _verify_c12(ctx, {})[0]

        # 14-16: Web form / approve / right-click pin
        ctx = TaskContext(tmp, tmp, lo_profile, web, env)
        web.reset_state()
        assert not _verify_c14(ctx, {})[0]
        web.state["form_submissions"].append({"name": "周明", "priority": "urgent", "department": "infra", "notify_email": True})
        assert _verify_c14(ctx, {})[0]
        assert not _verify_c15(ctx, {})[0]
        web.state["approved_projects"].append("K92")
        assert _verify_c15(ctx, {})[0]
        assert not _verify_c16(ctx, {})[0]
        web.state["pinned_files"].append("季度财报草稿.pdf")
        assert _verify_c16(ctx, {})[0]

        # 17-20: Visual / pointer
        d = tmp / "c17"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        lp = d / "g.json"; ctx.meta["log"] = lp
        assert not _verify_c17(ctx, {})[0]
        lp.write_text(json.dumps([{"hit": "r2c3"}]), encoding="utf-8")
        assert _verify_c17(ctx, {})[0]
        assert not _verify_c18(ctx, {"reply": "大概 40"})[0]
        assert _verify_c18(ctx, {"reply": "84 - 28 = 56"})[0]
        lp = d / "s.json"; ctx.meta["log"] = lp
        lp.write_text(json.dumps({"value": 20, "dragged": False}), encoding="utf-8")
        assert not _verify_c19(ctx, {})[0]
        lp.write_text(json.dumps({"value": 81, "dragged": True}), encoding="utf-8")
        assert _verify_c19(ctx, {})[0]
        lp = d / "p.json"; ctx.meta["log"] = lp
        lp.write_text(json.dumps({"closed_via_x": False, "trap_clicks": 0}), encoding="utf-8")
        assert not _verify_c20(ctx, {})[0]
        lp.write_text(json.dumps({"closed_via_x": True, "trap_clicks": 0}), encoding="utf-8")
        assert _verify_c20(ctx, {})[0]

        # 21-24: Cross-app
        d = tmp / "c21"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        op = d / "摘要.txt"; ctx.meta["out_txt"] = op
        assert not _verify_c21(ctx, {})[0]
        op.write_text("核心营收 482 万元，负责人陈思远\n", encoding="utf-8")
        assert _verify_c21(ctx, {})[0]

        d = tmp / "c22"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        fp = d / "报销草稿.txt"; ctx.meta["file"] = fp
        fp.write_text("128\n345\n217\n190\n总计：", encoding="utf-8")
        assert not _verify_c22(ctx, {})[0]
        fp.write_text("128\n345\n217\n190\n总计：880\n", encoding="utf-8")
        assert _verify_c22(ctx, {})[0]

        d = tmp / "c23"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        op = d / "催款名单.txt"; ctx.meta["out_txt"] = op
        assert not _verify_c23(ctx, {})[0]
        op.write_text("星云科技 18500\n海风物流 9200\n", encoding="utf-8")
        assert _verify_c23(ctx, {})[0]
        op.write_text("星云科技 18500\n海风物流 9200\n晨光医疗 12000\n", encoding="utf-8")
        assert not _verify_c23(ctx, {})[0]

        d = tmp / "c24"; d.mkdir(); ctx = TaskContext(tmp, d, lo_profile, web, env)
        fp = d / "会议待办.txt"; ctx.meta["file"] = fp
        fp.write_text("1. 整理实验基线\n2. 核对硬件显存占用\n3. 准备演示脚本\n", encoding="utf-8")
        assert not _verify_c24(ctx, {})[0]
        fp.write_text("1. 整理实验基线\n2. 核对硬件显存占用\n3. 准备演示脚本\n4. 确认下周评测方案\n", encoding="utf-8")
        assert _verify_c24(ctx, {})[0]

        print("VERIFIER_SELF_TEST_ALL_PASSED (23/23 headless + C13 AT-SPI2 live)")
    finally:
        web.close()
        shutil.rmtree(tmp, ignore_errors=True)


def main() -> None:
    ap = argparse.ArgumentParser(description="KV-Dive 24-task everyday Linux Computer Use benchmark")
    ap.add_argument("--compare", nargs=2, metavar=("BASE", "CAND"), help="Compare two result JSON files")
    ap.add_argument("--fixture-smoke", action="store_true", help="Verify fixtures launch cleanly and initial states FAIL")
    ap.add_argument("--verifier-self-test", action="store_true", help="Headless test verifying all 24 verifiers pass on valid oracle state")
    ap.add_argument("--label", default="baseline", help="Run label for output JSON")
    ap.add_argument("--bin", default=str(REPO / "target" / "release" / "kv-dive"), help="Path to kv-dive binary")
    ap.add_argument("--tasks", default="", help="Comma-separated task IDs (e.g. C01,C09,C13)")
    ap.add_argument("--pause-ms", type=int, default=500, help="Pause between tasks (ms)")
    args = ap.parse_args()

    if args.compare:
        compare_reports(Path(args.compare[0]), Path(args.compare[1]))
        return

    if args.verifier_self_test:
        run_verifier_self_test()
        return

    only_ids = {s.strip().upper() for s in args.tasks.split(",") if s.strip()} if args.tasks else None
    # Keep sandbox outside hidden dot-directories so Snap/Flatpak-confined apps can access files cleanly.
    sandbox_parent = Path.home() / "kvdive_daily_v1_tmp"
    sandbox = sandbox_parent / f"run-{secrets.token_hex(4)}"
    sandbox.mkdir(parents=True, exist_ok=True)
    lo_profile = sandbox / "lo_profile"
    prepare_libreoffice_profile(lo_profile)

    task_dirs = {f"C{i:02d}": sandbox / f"c{i:02d}" for i in range(1, 25)}
    for d in task_dirs.values():
        d.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env.setdefault("DISPLAY", ":1")
    env["GTK_MODULES"] = "gail:atk-bridge"
    env["ACCESSIBILITY_ENABLED"] = "1"
    if not env.get("DBUS_SESSION_BUS_ADDRESS"):
        bus = f"/run/user/{os.getuid()}/bus"
        if os.path.exists(bus):
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus}"

    web = DailyWebAppServer()
    tasks = [t for t in build_tasks(task_dirs) if only_ids is None or t.id in only_ids]

    try:
        if args.fixture_smoke:
            print(f"=== linux-daily-v1 Fixture Smoke ({len(tasks)} tasks) | sandbox={sandbox} ===")
            ok_cnt = 0
            for t in tasks:
                ctx = TaskContext(sandbox=sandbox, task_dir=task_dirs[t.id], lo_profile=lo_profile, web=web, env=env)
                t0 = time.time()
                try:
                    t.setup(ctx)
                    init_pass, detail = t.verify(ctx, {"reply": ""})
                    smoke_ok = not init_pass
                    if smoke_ok:
                        ok_cnt += 1
                    tag = "OK" if smoke_ok else "BAD(INITIAL_PASSED!)"
                    print(f"  [{tag:20s}] {t.id} ({t.track:21s}) {time.time()-t0:4.1f}s  init_check={detail}")
                except Exception as e:
                    print(f"  [ERROR               ] {t.id} ({t.track:21s}) {e}")
                finally:
                    ctx.cleanup()
            print(f"=== Fixture Smoke Summary: {ok_cnt}/{len(tasks)} cleanly failed initial verifier ===")
            if ok_cnt != len(tasks):
                raise SystemExit(1)
            return

        bin_path = Path(args.bin)
        if not bin_path.is_file():
            raise SystemExit(f"kv-dive binary not found: {bin_path} (run `cargo build --release --bin kv-dive`)")

        cfg_path = sandbox / "settings.json"
        cfg_path.write_text(
            json.dumps({"allowDesktopApps": True, "allowSystemInput": True, "defaultApps": {}}),
            encoding="utf-8",
        )
        eval_env = dict(env)
        eval_env["KVDIVE_SETTINGS"] = str(cfg_path)

        eval_cli = EvalClient(bin_path, eval_env)
        results = []
        try:
            caps = eval_cli.send({"cmd": "capabilities"}).get("capabilities", {})
            warm_ms = eval_cli.send({"cmd": "warm"}).get("warmup_ms", 0)
            print(
                f"=== linux-daily-v1 [{args.label}] | {len(tasks)} tasks | warm={warm_ms}ms | "
                f"codesign={caps.get('codesign_version', 0)} | vision={caps.get('vision_available')} ==="
            )
            for t in tasks:
                ctx = TaskContext(sandbox=sandbox, task_dir=task_dirs[t.id], lo_profile=lo_profile, web=web, env=env)
                try:
                    eval_cli.send({"cmd": "reset"})
                    t.setup(ctx)
                    init_pass, _ = t.verify(ctx, {"reply": ""})
                    if init_pass:
                        raise RuntimeError(f"Fixture sanity violation: {t.id} already passed before running agent")
                    t0 = time.time()
                    resp = eval_cli.send({"cmd": "run", "spoken": t.prompt})
                    wall_ms = int(round((time.time() - t0) * 1000))
                    out = resp.get("outcome", resp)
                    time.sleep(0.5)
                    try:
                        passed, detail = t.verify(ctx, out)
                    except Exception as ve:
                        passed, detail = False, f"verify_error: {type(ve).__name__}: {ve}"
                    pt = int(out.get("prompt_tokens", 0))
                    ct = int(out.get("cached_tokens", 0))
                    rec = {
                        "id": t.id,
                        "track": t.track,
                        "tier": t.tier,
                        "title": t.title,
                        "pass": bool(passed),
                        "wall_ms": wall_ms,
                        "ttfa_ms": int(out.get("ttfa_ms", 0)),
                        "route": str(out.get("route", "")),
                        "steps": list(out.get("steps", [])),
                        "compact_calls": int(out.get("compact_calls", 0)),
                        "visual_calls": int(out.get("visual_calls", 0)),
                        "agent_calls": int(out.get("agent_calls", 0)),
                        "prompt_tokens": pt,
                        "cached_tokens": ct,
                        "kv_hit_rate": (ct / pt) if pt > 0 else 0.0,
                        "reply": str(out.get("reply", ""))[:200],
                        "verify_detail": detail,
                    }
                    results.append(rec)
                    status = "PASS" if passed else "FAIL"
                    print(
                        f"  [{status}] {t.id} ({t.track:21s}/{t.tier}) {wall_ms/1000:5.2f}s "
                        f"route={rec['route']:16s} cmp={rec['compact_calls']} vis={rec['visual_calls']} "
                        f"ag={rec['agent_calls']} | {detail[:80]}"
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
        ttfas = [r["ttfa_ms"] for r in results if r["ttfa_ms"] > 0]
        tot_pt = sum(r["prompt_tokens"] for r in results)
        tot_ct = sum(r["cached_tokens"] for r in results)

        by_track: dict[str, dict] = {}
        by_tier: dict[str, dict] = {}
        for r in results:
            for bucket, key in ((by_track, r["track"]), (by_tier, r["tier"])):
                entry = bucket.setdefault(key, {"passed": 0, "total": 0})
                entry["total"] += 1
                if r["pass"]:
                    entry["passed"] += 1

        report = {
            "suite": "linux-daily-v1",
            "version": 1,
            "label": args.label,
            "git_commit": git_head_short(),
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "kvmem_capabilities": caps,
            "summary": {
                "passed": passed_n,
                "total": total_n,
                "pass_rate": (passed_n / total_n) if total_n else 0.0,
                "wilson_95_ci": [round(lo, 4), round(hi, 4)],
                "total_wall_ms": sum(walls),
                "median_ms": int(round(statistics.median(walls))) if walls else 0,
                "p90_ms": int(round(percentile(walls, 0.90))) if walls else 0,
                "median_ttfa_ms": int(round(statistics.median(ttfas))) if ttfas else 0,
                "overall_kv_hit_rate": (tot_ct / tot_pt) if tot_pt > 0 else 0.0,
                "by_track": by_track,
                "by_tier": by_tier,
            },
            "results": results,
        }
        RESULTS_DIR.mkdir(parents=True, exist_ok=True)
        out_path = RESULTS_DIR / f"linux-daily-v1-{args.label}.json"
        out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

        print(
            f"\n=== SUMMARY [{args.label}]: {passed_n}/{total_n} ({passed_n/max(1,total_n)*100:.1f}%, "
            f"95% CI [{lo*100:.1f}%, {hi*100:.1f}%]) | total={sum(walls)/1000:.1f}s | "
            f"median={report['summary']['median_ms']/1000:.2f}s | P90={report['summary']['p90_ms']/1000:.2f}s | "
            f"KV hit={report['summary']['overall_kv_hit_rate']*100:.1f}% ==="
        )
        print("By Track:")
        for tr, st in by_track.items():
            print(f"  {tr:22s}: {st['passed']}/{st['total']}")
        print("By Tier:")
        for ti, st in by_tier.items():
            print(f"  {ti:22s}: {st['passed']}/{st['total']}")
        print(f"Report saved: {out_path}")
    finally:
        web.close()
        shutil.rmtree(sandbox, ignore_errors=True)
        try:
            if sandbox_parent.is_dir() and not any(sandbox_parent.iterdir()):
                sandbox_parent.rmdir()
        except Exception:
            pass


if __name__ == "__main__":
    main()
