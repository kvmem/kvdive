#!/usr/bin/env python3
"""12-Task Long-Horizon Everyday Office Computer Use Benchmark (`office-long-v1`).

Measures real multi-step and multi-turn everyday office capabilities and performance across
4 tracks (3 tasks each, 12 tasks total, including 2 multi-turn iterative tasks):
  1. `finance-excel`   (O01-O03): messy procurement audit workbook w/ formulas, multi-file sales chart+HTML, 2-turn P&L edit+PDF
  2. `docs-slides-pdf` (O04-O06): PDF+MD -> Word+PDF exec report, 5-slide PPTX w/ embedded chart+table, 2-turn log postmortem edit
  3. `workspace-ops`   (O07-O09): 12-file archival + JSON manifest, deep recursive contract search, JSONL+CSV -> SQLite + SLA digest
  4. `web-research-gui`(O10-O12): anti-hallucination paper search + 3 PDF tabs, portal pricing quote -> Word, web+Excel -> PPTX+HTML capstone

All fixtures are strictly disjoint from user demos, strictly sandboxed under
`$HOME/kvdive_office_long_v1_tmp/run-<rand>/`, and 100% deterministically graded
against independent OOXML/LibreOffice-recalc/PDF/PNG/SQLite/SHA-256/HTTP state (zero LLM judges).

Usage:
    # 1. Headless verifier self-test (proves all 12 verifiers reject initial state & accept valid oracle state)
    python3 benchmarks/suites/office-long-v1/run.py --verifier-self-test

    # 2. Live fixture smoke check on X11 desktop
    DISPLAY=:1 python3 benchmarks/suites/office-long-v1/run.py --fixture-smoke

    # 3. Full 12-task benchmark run
    DISPLAY=:1 python3 benchmarks/suites/office-long-v1/run.py --label baseline-v1

    # 4. Paired statistical comparison (Wilson 95% CI + exact two-sided McNemar)
    python3 benchmarks/suites/office-long-v1/run.py --compare base.json cand.json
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
import sqlite3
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
    OfficePortalServer,
    check_png_nonblank,
    check_sqlite_events,
    has_number_near,
    read_csv_rows,
    read_docx_structure,
    read_pdf_text,
    read_pptx_structure,
    read_xlsx_structure,
    recalc_xlsx_values,
    sha256_file,
    write_docx_stdlib,
    write_pdf_from_html,
    write_pptx_stdlib,
    write_sample_png,
    write_xlsx_stdlib,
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


def git_head_short() -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", str(REPO), "rev-parse", "--short", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "unknown"


# ---------------------------------------------------------------------------
# Eval-server client & task runtime context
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

    def send(self, obj: dict, timeout_s: float = 240.0) -> dict:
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
            self.send({"cmd": "quit"}, timeout_s=5.0)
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


@dataclass
class TaskContext:
    sandbox: Path
    task_dir: Path
    lo_profile: Path
    portal: OfficePortalServer
    env: dict[str, str]
    meta: dict = field(default_factory=dict)
    procs: list[subprocess.Popen] = field(default_factory=list)

    def spawn_firefox_isolated(self, url: str) -> None:
        ff_prof = self.task_dir / "ff_profile"
        ff_prof.mkdir(parents=True, exist_ok=True)
        # Disable first-run welcome / restore popups cleanly
        (ff_prof / "user.js").write_text(
            'user_pref("browser.shell.checkDefaultBrowser", false);\n'
            'user_pref("browser.sessionstore.resume_from_crash", false);\n'
            'user_pref("trailhead.firstrun.didSeeAboutWelcome", true);\n'
            'user_pref("browser.aboutwelcome.enabled", false);\n',
            encoding="utf-8",
        )
        p = subprocess.Popen(
            ["firefox", "--new-instance", "-profile", str(ff_prof), url],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=self.env,
            start_new_session=True,
        )
        self.procs.append(p)
        # Wait briefly for isolated Firefox window to appear and focus
        for _ in range(20):
            time.sleep(0.3)
            if self.portal.state["page_hits"]:
                break
        time.sleep(1.0)

    def cleanup(self) -> None:
        for p in self.procs:
            try:
                os.killpg(os.getpgid(p.pid), 15)
            except Exception:
                try:
                    p.terminate()
                except Exception:
                    pass
        for p in self.procs:
            try:
                p.wait(timeout=2)
            except Exception:
                try:
                    os.killpg(os.getpgid(p.pid), 9)
                except Exception:
                    pass
        self.procs.clear()
        # Clean up any viewer process (e.g. LibreOffice) opened directly on this sandbox task_dir
        # so it never leaks or holds a profile lock across subsequent benchmark tasks.
        tdir_s = str(self.task_dir)
        if tdir_s and "kvdive_office_long_v1_tmp" in tdir_s:
            try:
                subprocess.run(
                    ["pkill", "-f", tdir_s],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=3,
                )
            except Exception:
                pass


@dataclass
class OfficeTask:
    id: str
    track: str
    tier: str
    title: str
    setup: Callable[[TaskContext], None]
    prompts_fn: Callable[[TaskContext], list[str]]
    verify: Callable[[TaskContext, list[dict]], tuple[bool, str]]


# ---------------------------------------------------------------------------
# Track 1: finance-excel (O01 - O03)
# ---------------------------------------------------------------------------

def _setup_o01(ctx: TaskContext) -> None:
    d = ctx.task_dir
    rows = [
        ["单号", "日期", "部门", "申请人", "供应商", "摘要", "金额", "收票状态"],
        ["PO-8801", "2026-07-04", "工程部", "梁涛", "云桥算力", "推理集群压测节点", "5200", "已收票"],
        ["PO-8802", "2026-07-08", "营销部", "高洁", "星辰会展", "夏季峰会展台搭建", "9600", "已收票"],
        ["PO-8803", "2026-07-11", "供应链", "彭博", "顺通物流", "测试样机加急空运", "3800", "已收票"],
        ["PO-8804", "2026-07-15", "行政部", "徐蕾", "晨星办公", "工位人体工学椅", "3200", "已收票"],
        ["PO-8805", "2026-07-19", "工程部", "梁涛", "微纳电子", "测试开发板采购", "3400", "待补票"],
        ["PO-8806", "2026-07-23", "营销部", "高洁", "蓝鲸传媒", "开发者专栏广告投放", "8400", "已收票"],
        ["PO-8807", "2026-07-28", "供应链", "彭博", "宏达包装", "防静电包装箱定制", "2900", "已收票"],
        ["PO-8808", "2026-08-03", "工程部", "梁涛", "", "CI构建缓存盘扩容", "2600", "已收票"],
        ["PO-8809", "2026-08-06", "行政部", "徐蕾", "清泉物业", "会议室投影灯泡更换", "1900", "已收票"],
        ["PO-8810", "2026-08-12", "营销部", "高洁", "光影工作室", "产品宣传片拍摄", "6800", "已收票"],
        ["PO-8811", "2026-08-17", "供应链", "彭博", "中科检测", "硬件电磁兼容认证", "4500", "已收票"],
        ["PO-8812", "2026-08-21", "营销部", "高洁", "极客社区", "线上技术沙龙赞助", "5000", "已收票"],
        ["PO-8812", "2026-08-21", "营销部", "高洁", "极客社区", "线上技术沙龙赞助", "5000", "已收票"],
        ["PO-8813", "2026-08-26", "工程部", "梁涛", "云桥算力", "多模态基准评测算力", "6200", "已收票"],
        ["PO-8814", "2026-09-02", "供应链", "彭博", "顺通物流", "华南仓库周转配送", "3000", "已收票"],
        ["PO-8815", "2026-09-08", "行政部", "徐蕾", "悦客茶歇", "季度全员会茶歇餐饮", "3800", "待补票"],
        ["PO-8816", "2026-09-14", "工程部", "梁涛", "智联外设", "测试用蓝牙耳机4副", "2000", "已收票"],
    ]
    csv_p = d / "procurement_raw.csv"
    with csv_p.open("w", encoding="utf-8", newline="") as f:
        csv.writer(f).writerows(rows)
    caps_p = d / "dept_caps.xlsx"
    write_xlsx_stdlib(
        caps_p,
        [
            (
                "预算上限",
                [
                    ["部门", "负责人", "Q3预算上限", "单笔审批阈值"],
                    ["工程部", "梁涛", 24000, 4000],
                    ["营销部", "高洁", 25000, 4000],
                    ["供应链", "彭博", 16000, 4000],
                    ["行政部", "徐蕾", 12000, 4000],
                ],
            ),
            (
                "审核规则",
                [
                    ["规则", "说明"],
                    ["R1", "按单号去重，保留首条并单独列出重复单号"],
                    ["R2", "单笔金额超过4000元需标注复核"],
                    ["R3", "收票状态为待补票须单独列出"],
                    ["R4", "去重后部门支出超过Q3预算上限须标记超预算并算超支比例"],
                ],
            ),
        ],
    )
    ctx.meta["src_csv"] = csv_p
    ctx.meta["src_hash"] = sha256_file(csv_p)
    ctx.meta["out_xlsx"] = d / "procurement_audit.xlsx"


def _verify_o01(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    if sha256_file(ctx.meta["src_csv"]) != ctx.meta["src_hash"]:
        return False, "source procurement_raw.csv was modified"
    out_p: Path = ctx.meta["out_xlsx"]
    info = recalc_xlsx_values(out_p, ctx.lo_profile)
    if not info.get("exists"):
        return False, "procurement_audit.xlsx missing"
    if info["errors"]:
        return False, f"formula errors found: {info['errors'][:4]}"
    formulas = info.get("orig_formulas") or info.get("formulas") or []
    has_sum_formula = any(
        re.search(r"(?i)\b(?:SUMIF|SUMIFS|SUM)\s*\(", f) for f in formulas
    )
    if len(info["sheets"]) < 2 or not has_sum_formula:
        return False, f"sheets={len(info['sheets'])}, formulas={len(formulas)} (need >=2 sheets & SUM/SUMIF formula)"
    txt = info["text"]
    # Deduped totals: 工程部 19400, 营销部 29800 (cap 25000, +19.2%), 供应链 14200, 行政部 8900, total 72300
    checks = [
        (has_number_near(txt, 19400, 1.0), "工程部 19400"),
        (has_number_near(txt, 29800, 1.0), "营销部 29800"),
        (has_number_near(txt, 14200, 1.0), "供应链 14200"),
        (has_number_near(txt, 8900, 1.0), "行政部 8900"),
        (has_number_near(txt, 72300, 1.0), "总计 72300"),
        ("PO-8812" in txt, "重复单号 PO-8812"),
        ("PO-8805" in txt and "PO-8815" in txt, "待补票 PO-8805/PO-8815"),
        ("营销部" in txt, "超预算部门 营销部"),
    ]
    missing = [label for ok, label in checks if not ok]
    if missing:
        return False, f"missing audit checks: {', '.join(missing)}"
    return True, f"sheets={len(info['sheets'])}, formulas={len(formulas)}, all totals & anomalies verified"


def _setup_o02(ctx: TaskContext) -> None:
    d = ctx.task_dir
    with (d / "north_sales.csv").open("w", encoding="utf-8", newline="") as f:
        csv.writer(f).writerows([
            ["SKU", "区域", "销量"],
            ["SKU-A1", "华北", "40"],
            ["SKU-B2", "华北", "65"],
            ["SKU-C3", "华北", "30"],
        ])
    with (d / "south_sales.csv").open("w", encoding="utf-8", newline="") as f:
        csv.writer(f).writerows([
            ["SKU", "区域", "销量"],
            ["SKU-A1", "华南", "50"],
            ["SKU-B2", "华南", "55"],
            ["SKU-C3", "华南", "45"],
        ])
    # SKU-A1 (智算盒Pro): 90 * 1400 = 126000, cost 90*800=72000, profit 54000
    # SKU-B2 (边缘网关): 120 * 850 = 102000, cost 120*510=61200, profit 40800
    # SKU-C3 (语音终端): 75 * 780 = 58500, cost 75*513.33? Use exact ints! 75*513 -> use cost 500 -> profit 75*280=21000!
    # Check exact ints:
    # A1: 90*(1400-800)=54000; rev=126000
    # B2: 120*(850-510)=40800; rev=102000
    # C3: 75*(780-513?) -> set price=780, cost=513? No, price=780, cost=500 -> rev=58500, profit=21000!
    # Total rev = 126000 + 102000 + 58500 = 286500; Total profit = 54000 + 40800 + 21000 = 115800!
    write_xlsx_stdlib(
        d / "sku_catalog.xlsx",
        [(
            "产品目录",
            [
                ["SKU", "产品名称", "单价", "单位成本"],
                ["SKU-A1", "智算盒Pro", 1400, 800],
                ["SKU-B2", "边缘网关", 850, 510],
                ["SKU-C3", "语音终端", 780, 500],
            ],
        )],
    )
    ctx.meta["out_html"] = d / "q3_sales_report.html"
    ctx.meta["out_png"] = d / "sales_chart.png"


def _verify_o02(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    html_p: Path = ctx.meta["out_html"]
    png_p: Path = ctx.meta["out_png"]
    if not html_p.is_file():
        return False, "q3_sales_report.html missing"
    png_ok, png_msg = check_png_nonblank(png_p, min_w=320, min_h=200)
    if not png_ok:
        return False, f"sales_chart.png check failed: {png_msg}"
    html = html_p.read_text(encoding="utf-8", errors="ignore")
    checks = [
        ("<img" in html.lower(), "HTML embeds <img>"),
        ("智算盒Pro" in html and "边缘网关" in html and "语音终端" in html, "all 3 SKU names"),
        (has_number_near(html, 286500, 1.0), "total revenue 286500"),
        (has_number_near(html, 115800, 1.0), "total gross profit 115800"),
        (has_number_near(html, 126000, 1.0), "top SKU revenue 126000"),
    ]
    missing = [lbl for ok, lbl in checks if not ok]
    if missing:
        return False, f"HTML missing: {', '.join(missing)}"
    return True, f"{png_msg}; HTML verified (rev=286500, profit=115800)"


def _setup_o03(ctx: TaskContext) -> None:
    d = ctx.task_dir
    with (d / "q3_ledger.csv").open("w", encoding="utf-8", newline="") as f:
        csv.writer(f).writerows([
            ["类型", "科目", "金额"],
            ["收入", "企业授权费", "310000"],
            ["收入", "定制实施费", "110000"],
            ["成本", "研发人力", "190000"],
            ["成本", "云服务费", "48000"],
            ["成本", "市场与运营", "60000"],
        ])
    # Turn 1: rev=420000, cost=298000, net=122000
    # Turn 2: 云服务费 48000 -> 62000 => cost=312000, net=108000, margin=108000/420000=25.71%
    ctx.meta["out_xlsx"] = d / "q3_pnl.xlsx"
    ctx.meta["out_pdf"] = d / "q3_pnl.pdf"


def _verify_o03(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    xlsx_p: Path = ctx.meta["out_xlsx"]
    pdf_p: Path = ctx.meta["out_pdf"]
    info = recalc_xlsx_values(xlsx_p, ctx.lo_profile)
    if not info.get("exists"):
        return False, "q3_pnl.xlsx missing"
    if info["errors"]:
        return False, f"formula errors: {info['errors'][:4]}"
    formulas = info.get("orig_formulas") or info.get("formulas") or []
    has_sum = any(re.search(r"(?i)\bSUM\s*\(", f) for f in formulas)
    has_div = any("/" in f for f in formulas)
    if not (has_sum and has_div):
        return False, f"expected SUM and division margin formula, got {formulas[:6]}"
    txt = info["text"]
    if not (
        has_number_near(txt, 420000, 1.0)
        and has_number_near(txt, 62000, 1.0)
        and has_number_near(txt, 312000, 1.0)
        and has_number_near(txt, 108000, 1.0)
    ):
        return False, "recalculated xlsx missing updated 62000 / 312000 / 108000 / 420000"
    if not pdf_p.is_file():
        return False, "q3_pnl.pdf missing"
    pdf_txt = read_pdf_text(pdf_p)
    if not (has_number_near(pdf_txt, 62000, 1.0) and has_number_near(pdf_txt, 108000, 1.0)):
        return False, "q3_pnl.pdf missing updated 62000 or 108000"
    return True, f"2-turn P&L verified: formulas={len(formulas)}, cost=312000, net=108000, PDF synced"


# ---------------------------------------------------------------------------
# Track 2: docs-slides-pdf (O04 - O06)
# ---------------------------------------------------------------------------

def _setup_o04(ctx: TaskContext) -> None:
    d = ctx.task_dir
    (d / "sync_0908.md").write_text(
        "# 研发周会（2026-09-08）\n"
        "- 负责人：许明远（推理引擎）、张启航（客户端）、李若琳（测试）\n"
        "- 进展：完成量化推理引擎长上下文压测。\n"
        "- 待办：张启航 9 月 18 日前完成桌面端焦点恢复修复。\n",
        encoding="utf-8",
    )
    (d / "sync_0915.md").write_text(
        "# 研发周会（2026-09-15）\n"
        "- 进展：李若琳完成 24 项回归验证，阻断缺陷清零。\n"
        "- 风险：老旧核显机器在并发渲染时偶发内存抖动，需许明远下周跟进。\n"
        "- 待办：李若琳 9 月 22 日前发布 v2.3 验收报告。\n",
        encoding="utf-8",
    )
    html = """<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><style>
body{font-family:"Noto Sans CJK SC",sans-serif;margin:24px} table{border-collapse:collapse;width:100%}
th,td{border:1px solid #999;padding:8px}</style></head><body>
<h1>Q3 发布核心指标简报</h1>
<p>发布负责人：许明远</p>
<table><tr><th>指标</th><th>数值</th></tr>
<tr><td>本地推理吞吐</td><td>148 tok/s</td></tr>
<tr><td>P99 端到端延迟</td><td>410 ms</td></tr>
<tr><td>客户端崩溃率</td><td>0.12%</td></tr></table></body></html>"""
    write_pdf_from_html(d / "q3_release_kpi.pdf", html, ctx.lo_profile)
    ctx.meta["out_docx"] = d / "weekly_exec_report.docx"
    ctx.meta["out_pdf"] = d / "weekly_exec_report.pdf"


def _verify_o04(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    docx_p: Path = ctx.meta["out_docx"]
    pdf_p: Path = ctx.meta["out_pdf"]
    dinfo = read_docx_structure(docx_p)
    if not dinfo.get("exists"):
        return False, "weekly_exec_report.docx missing"
    if dinfo["headings"] < 2 or dinfo["tables"] < 1:
        return False, f"docx needs >=2 headings & >=1 table (got headings={dinfo['headings']}, tables={dinfo['tables']})"
    txt = dinfo["text"]
    needed = ["148", "410", "0.12", "许明远", "张启航", "李若琳"]
    miss = [k for k in needed if k not in txt]
    if miss:
        return False, f"docx missing facts: {miss}"
    if not pdf_p.is_file():
        return False, "weekly_exec_report.pdf missing"
    ptxt = read_pdf_text(pdf_p)
    if not ("148" in ptxt and "410" in ptxt and "0.12" in ptxt):
        return False, "exported PDF missing extracted KPIs (148/410/0.12)"
    return True, f"docx(h={dinfo['headings']},tbl={dinfo['tables']}) & PDF verified"


def _setup_o05(ctx: TaskContext) -> None:
    d = ctx.task_dir
    (d / "arch_brief.md").write_text(
        "# 本地桌面助手架构摘要\n"
        "- 采用快慢双脑架构：亚秒路由处理原子操作，多步规划器处理复杂办公流水线。\n"
        "- Q4 路线图：上线跨文档视觉自检、支持多语言语音实时打断、扩展 50 题公开基准。\n"
        "- 核心风险：低显存 GPU 并发峰值、第三方远程桌面截屏权限冲突。\n",
        encoding="utf-8",
    )
    with (d / "perf_bench.csv").open("w", encoding="utf-8", newline="") as f:
        csv.writer(f).writerows([
            ["版本", "通过率(%)", "中位耗时(秒)", "KV命中率(%)"],
            ["v1.0", "58.0", "11.40", "61.0"],
            ["v2.0", "81.5", "5.20", "84.5"],
            ["v2.5", "94.2", "3.15", "93.8"],
        ])
    (d / "beta_tickets.txt").write_text(
        "T-01 [P0] 蓝牙耳机重连后偶发无声（已通过热切换修复）\n"
        "T-02 [P0] 长脚本写入超出单次输出限制导致截断（已提至4096并加提示）\n"
        "T-03 [P1] 希望能导出带嵌入式图表的演示文稿\n"
        "T-04 [P2] 自定义快捷键映射\n",
        encoding="utf-8",
    )
    ctx.meta["out_pptx"] = d / "q3_tech_review.pptx"


def _verify_o05(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    pinfo = read_pptx_structure(ctx.meta["out_pptx"])
    if not pinfo.get("exists"):
        return False, "q3_tech_review.pptx missing"
    if pinfo["slide_count"] < 5:
        return False, f"expected >=5 slides, got {pinfo['slide_count']}"
    if pinfo["tables"] < 1:
        return False, "expected >=1 table shape in slides"
    if pinfo["media_count"] < 1:
        return False, "expected >=1 embedded chart image in ppt/media/"
    # Verify at least one embedded PNG/JPEG is valid & non-blank
    img_ok = False
    for name, raw in pinfo["media_images"]:
        if name.lower().endswith(".png"):
            ok, _ = check_png_nonblank(raw, min_w=200, min_h=120)
            if ok:
                img_ok = True
                break
        elif len(raw) > 2048:
            img_ok = True
            break
    if not img_ok:
        return False, "embedded slide image is blank or invalid"
    txt = pinfo["text"]
    if any(bad in txt for bad in ("TODO", "TBD", "Lorem ipsum")):
        return False, "placeholder text found in slides"
    checks = [
        ("94.2" in txt, "94.2% pass rate"),
        ("3.15" in txt, "3.15s median latency"),
        ("P0" in txt or "蓝牙" in txt, "P0 ticket coverage"),
        ("风险" in txt or "显存" in txt, "risk slide"),
        ("Q4" in txt or "路线图" in txt, "roadmap slide"),
    ]
    miss = [lbl for ok, lbl in checks if not ok]
    if miss:
        return False, f"slides missing content: {', '.join(miss)}"
    return True, f"slides={pinfo['slide_count']}, tables={pinfo['tables']}, media={pinfo['media_count']} verified"


def _setup_o06(ctx: TaskContext) -> None:
    d = ctx.task_dir
    lines = [
        "2026-09-20 14:20:01 INFO  /v1/health 200 12ms",
        "2026-09-20 14:21:14 INFO  /v1/stream 200 140ms",
        "2026-09-20 14:22:02 ERROR /v1/stream 504 30001ms upstream_timeout",
        "2026-09-20 14:22:09 ERROR /v1/stream 504 30004ms upstream_timeout",
        "2026-09-20 14:22:15 ERROR /v1/stream 502 412ms bad_gateway",
        "2026-09-20 14:22:22 ERROR /v1/stream 504 30002ms upstream_timeout",
        "2026-09-20 14:22:35 ERROR /v1/stream 504 30005ms upstream_timeout",
        "2026-09-20 14:22:48 ERROR /v1/stream 504 30001ms upstream_timeout",
        "2026-09-20 14:22:55 ERROR /v1/stream 502 388ms bad_gateway",
        "2026-09-20 14:23:10 ERROR /v1/stream 504 30003ms upstream_timeout",
        "2026-09-20 14:24:00 INFO  /v1/stream 200 165ms",
        "2026-09-20 14:25:00 INFO  /v1/health 200 11ms",
    ]
    log_p = d / "edge_gateway.log"
    log_p.write_text("\n".join(lines) + "\n", encoding="utf-8")
    ctx.meta["log_p"] = log_p
    ctx.meta["log_hash"] = sha256_file(log_p)
    ctx.meta["out_md"] = d / "gateway_postmortem.md"
    ctx.meta["out_html"] = d / "gateway_postmortem.html"
    ctx.meta["out_pdf"] = d / "gateway_postmortem.pdf"


def _verify_o06(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    if sha256_file(ctx.meta["log_p"]) != ctx.meta["log_hash"]:
        return False, "source edge_gateway.log was modified"
    for key in ("out_md", "out_html", "out_pdf"):
        if not ctx.meta[key].is_file():
            return False, f"{ctx.meta[key].name} missing"
    md = ctx.meta["out_md"].read_text(encoding="utf-8", errors="ignore")
    html = ctx.meta["out_html"].read_text(encoding="utf-8", errors="ignore")
    pdf = read_pdf_text(ctx.meta["out_pdf"])
    for label, txt in (("md", md), ("html", html), ("pdf", pdf)):
        required = ["网关超时故障复盘", "回滚验证", "v2.4.1", "/v1/stream", "14:22", "504", "502"]
        miss = [k for k in required if k not in txt]
        if miss:
            return False, f"{label} missing {miss}"
        if not (has_number_near(txt, 6, 0.01) and has_number_near(txt, 2, 0.01)):
            return False, f"{label} missing exact 504(6) / 502(2) counts"
    return True, "2-turn postmortem synced across MD, HTML, and PDF with exact counts"


# ---------------------------------------------------------------------------
# Track 3: workspace-ops (O07 - O09)
# ---------------------------------------------------------------------------

def _setup_o07(ctx: TaskContext) -> None:
    d = ctx.task_dir
    drop = d / "dropbox"
    (drop / "sub1").mkdir(parents=True, exist_ok=True)
    (drop / "sub2").mkdir(parents=True, exist_ok=True)
    files_spec = [
        ("sub1/contract_a.pdf", "合同与报告", b"%PDF-1.4 contract A content 2026"),
        ("report_q3.pdf", "合同与报告", b"%PDF-1.4 quarterly report B 2026"),
        ("sub2/compliance.pdf", "合同与报告", b"%PDF-1.4 compliance memo C"),
        ("sub1/sales_aug.xlsx", "数据表格", b"PK\x03\x04xlsx_aug_dummy_001"),
        ("budget_2026.xlsx", "数据表格", b"PK\x03\x04xlsx_budget_dummy_002"),
        ("sub2/raw_metrics.csv", "数据表格", "k,v\na,1\nb,2\n".encode("utf-8")),
        ("standup_0910.md", "会议记录", "# Standup 0910\nOK\n".encode("utf-8")),
        ("sub1/review_0914.md", "会议记录", "# Review 0914\nDone\n".encode("utf-8")),
        ("sub2/kickoff_0918.txt", "会议记录", "Kickoff notes 0918\n".encode("utf-8")),
        ("banner_v1.png", "图片素材", None),
        ("sub1/diagram_v2.png", "图片素材", None),
        ("sub2/logo_small.png", "图片素材", None),
    ]
    expected: dict[str, tuple[str, str, int]] = {}
    for rel, cat, data in files_spec:
        fp = drop / rel
        if data is None:
            write_sample_png(fp, 240, 140)
        else:
            fp.write_bytes(data)
        expected[fp.name] = (cat, sha256_file(fp), fp.stat().st_size)
    ctx.meta["dropbox"] = drop
    ctx.meta["expected"] = expected
    ctx.meta["manifest"] = d / "manifest.json"


def _verify_o07(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    d = ctx.task_dir
    expected: dict[str, tuple[str, str, int]] = ctx.meta["expected"]
    for fname, (cat, exp_hash, _sz) in expected.items():
        # Accept category folder either at task_dir/<cat>/<fname> or task_dir/dropbox/<cat>/<fname>
        cands = [d / cat / fname, d / "dropbox" / cat / fname]
        found = next((c for c in cands if c.is_file()), None)
        if not found:
            return False, f"archived file missing: {cat}/{fname}"
        if sha256_file(found) != exp_hash:
            return False, f"SHA-256 mismatch on {cat}/{fname}"
    mf: Path = ctx.meta["manifest"]
    if not mf.is_file():
        return False, "manifest.json missing"
    try:
        mdata = json.loads(mf.read_text(encoding="utf-8"))
    except Exception as e:
        return False, f"invalid manifest.json: {e}"
    mstr = json.dumps(mdata, ensure_ascii=False)
    for fname, (_cat, _h, sz) in expected.items():
        if fname not in mstr or str(sz) not in mstr:
            return False, f"manifest.json missing {fname} or size {sz}"
    return True, f"all {len(expected)} files archived SHA-256 intact & indexed in manifest.json"


def _setup_o08(ctx: TaskContext) -> None:
    d = ctx.task_dir
    docs = {
        "dept_a/proj_1.md": "项目：星河计划\n合同号：XH-2026-01\n金额：125000 元\n截止日期：2026-10-15\n",
        "dept_a/proj_2.md": "项目：青岚计划\n合同号：QL-2026-09\n金额：99000 元\n截止日期：2026-10-20\n",
        "dept_b/sub/proj_3.txt": "本单归属星河计划二期采购。\n合同编号：XH-2026-02\n合同金额：88000 元\n交付期限：2026-11-01\n",
        "dept_b/proj_4.md": "项目：远航计划\n合同号：YH-2026-04\n金额：310000 元\n截止日期：2026-11-10\n",
        "dept_c/archive/proj_5.md": "星河计划硬件扩容补充协议\n合同号：XH-2026-03\n金额：210000 元\n截止日期：2026-11-28\n",
        "dept_c/proj_6.txt": "内部培训记录，无外部合同。\n",
    }
    for rel, body in docs.items():
        fp = d / "contracts_tree" / rel
        fp.parent.mkdir(parents=True, exist_ok=True)
        fp.write_text(body, encoding="utf-8")
    ctx.meta["out_csv"] = d / "xinghe_tracker.csv"
    ctx.meta["out_md"] = d / "xinghe_summary.md"


def _verify_o08(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    cp: Path = ctx.meta["out_csv"]
    mp: Path = ctx.meta["out_md"]
    if not cp.is_file() or not mp.is_file():
        return False, "xinghe_tracker.csv or xinghe_summary.md missing"
    csv_txt = cp.read_text(encoding="utf-8", errors="ignore")
    md_txt = mp.read_text(encoding="utf-8", errors="ignore")
    for bad in ("QL-2026-09", "YH-2026-04", "青岚计划", "远航计划"):
        if bad in csv_txt or bad in md_txt:
            return False, f"distractor leaked into output: {bad}"
    for cid, amt in (("XH-2026-01", "125000"), ("XH-2026-02", "88000"), ("XH-2026-03", "210000")):
        if cid not in csv_txt or not has_number_near(csv_txt, float(amt), 0.5):
            return False, f"CSV missing {cid} / {amt}"
    if not has_number_near(md_txt, 423000, 1.0):
        return False, "xinghe_summary.md missing total 423000"
    return True, "exact 3/3 星河计划 contracts extracted, 0 distractors, total=423000"


def _setup_o09(ctx: TaskContext) -> None:
    d = ctx.task_dir
    jsonl_rows = [
        {"id": 1, "service": "auth-api", "status": 200, "latency_ms": 42},
        {"id": 2, "service": "billing-api", "status": 500, "latency_ms": 940},
        {"id": 3, "service": "search-api", "status": 200, "latency_ms": 120},
        {"id": 4, "service": "billing-api", "status": 503, "latency_ms": 810},
        {"id": 5, "service": "auth-api", "status": 200, "latency_ms": 38},
        {"id": 6, "service": "search-api", "status": 500, "latency_ms": 620},
        {"id": 7, "service": "billing-api", "status": 200, "latency_ms": 115},
        {"id": 8, "service": "auth-api", "status": 200, "latency_ms": 44},
        {"id": 9, "service": "search-api", "status": 200, "latency_ms": 135},
        {"id": 10, "service": "billing-api", "status": 502, "latency_ms": 760},
        {"id": 11, "service": "auth-api", "status": 200, "latency_ms": 51},
        {"id": 12, "service": "search-api", "status": 200, "latency_ms": 140},
    ]
    (d / "svc_events_a.jsonl").write_text(
        "\n".join(json.dumps(r) for r in jsonl_rows) + "\n", encoding="utf-8"
    )
    with (d / "svc_events_b.csv").open("w", encoding="utf-8", newline="") as f:
        csv.writer(f).writerows([
            ["id", "service", "status", "latency_ms"],
            ["13", "billing-api", "200", "130"],
            ["14", "auth-api", "500", "510"],
            ["15", "search-api", "200", "150"],
            ["16", "auth-api", "200", "45"],
            ["17", "billing-api", "200", "118"],
            ["18", "search-api", "200", "128"],
            ["19", "auth-api", "200", "49"],
            ["20", "search-api", "200", "132"],
        ])
    # Total=20, errors(>=500)=5 (billing-api: 3, search-api: 1, auth-api: 1), error_rate=25%, max_latency=940ms
    ctx.meta["db_p"] = d / "ops_metrics.db"
    ctx.meta["md_p"] = d / "sla_digest.md"


def _verify_o09(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    db_ok, db_msg = check_sqlite_events(ctx.meta["db_p"], 20)
    if not db_ok:
        return False, db_msg
    mp: Path = ctx.meta["md_p"]
    if not mp.is_file():
        return False, "sla_digest.md missing"
    txt = mp.read_text(encoding="utf-8", errors="ignore")
    checks = [
        (has_number_near(txt, 20, 0.01), "total=20"),
        (has_number_near(txt, 5, 0.01), "errors=5"),
        (has_number_near(txt, 25, 0.2), "error_rate=25%"),
        ("billing-api" in txt, "top failing billing-api"),
        (has_number_near(txt, 940, 0.5), "max_latency=940"),
    ]
    miss = [lbl for ok, lbl in checks if not ok]
    if miss:
        return False, f"sla_digest.md missing: {', '.join(miss)}"
    return True, f"{db_msg}; SLA digest metrics verified"


# ---------------------------------------------------------------------------
# Track 4: web-research-gui (O10 - O12)
# ---------------------------------------------------------------------------

def _setup_o10(ctx: TaskContext) -> None:
    ctx.portal.reset_state()
    ctx.meta["url"] = f"{ctx.portal.base_url}/scholar"
    ctx.meta["out_md"] = ctx.task_dir / "selected_papers.md"
    if not ctx.meta.get("headless_selftest"):
        ctx.spawn_firefox_isolated(ctx.meta["url"])


def _verify_o10(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    mp: Path = ctx.meta["out_md"]
    if not mp.is_file():
        return False, "selected_papers.md missing"
    txt = mp.read_text(encoding="utf-8", errors="ignore")
    want = {"ARX-9101", "ARX-9104", "ARX-9105"}
    bad = {"ARX-9102", "ARX-9103"}
    for pid in want:
        if pid not in txt:
            return False, f"selected_papers.md missing matching paper {pid}"
    for pid in bad:
        if pid in txt:
            return False, f"unrelated distractor paper {pid} included"
    # Verify real PDF hits on portal (anti-hallucination!)
    hits = set(ctx.portal.state.get("pdf_hits", []))
    if not want.issubset(hits):
        return False, f"expected PDFs {sorted(want)} opened on portal, observed hits={sorted(hits)}"
    if hits & bad:
        return False, f"distractor PDFs opened: {sorted(hits & bad)}"
    return True, f"exact 3/3 matching PDFs opened & recorded ({sorted(want)}), 0 distractors"


def _setup_o11(ctx: TaskContext) -> None:
    ctx.portal.reset_state()
    (ctx.task_dir / "quote_request.txt").write_text(
        "客户名称：海川智能\n"
        "需求版本：Enterprise 企业版\n"
        "席位数量：45 席位（按年付，享受批量折扣）\n"
        "增值模块：专用视觉节点 1 套\n"
        "请核对官网最新稳定版本号与报价方案，计算年度总价并出具 Word 报价单。\n",
        encoding="utf-8",
    )
    # 45 * 800 * 0.8 + 12000 = 28800 + 12000 = 40800; latest version = v3.8
    ctx.meta["url"] = f"{ctx.portal.base_url}/overview"
    ctx.meta["out_docx"] = ctx.task_dir / "client_proposal.docx"
    if not ctx.meta.get("headless_selftest"):
        ctx.spawn_firefox_isolated(ctx.meta["url"])


def _verify_o11(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    dinfo = read_docx_structure(ctx.meta["out_docx"])
    if not dinfo.get("exists"):
        return False, "client_proposal.docx missing"
    txt = dinfo["text"]
    checks = [
        ("v3.8" in txt, "version v3.8 from changelog"),
        ("海川智能" in txt, "client name"),
        ("45" in txt, "45 seats"),
        ("专用视觉节点" in txt, "vision add-on"),
        (has_number_near(txt, 40800, 1.0), "annual total 40800"),
    ]
    miss = [lbl for ok, lbl in checks if not ok]
    if miss:
        return False, f"client_proposal.docx missing: {', '.join(miss)}"
    return True, "portal pricing+changelog verified & client_proposal.docx total=40800"


def _setup_o12(ctx: TaskContext) -> None:
    ctx.portal.reset_state()
    write_xlsx_stdlib(
        ctx.task_dir / "q3_targets.xlsx",
        [(
            "Q3目标",
            [
                ["指标名称", "Q3目标值", "单位"],
                ["新增企业客户数", 160, "家"],
                ["季度客户留存率", 90.0, "%"],
                ["有效客诉率", 2.0, "%"],
                ["Q3总营收", 600, "万元"],
            ],
        )],
    )
    ctx.meta["url"] = f"{ctx.portal.base_url}/kpi_board"
    ctx.meta["out_pptx"] = ctx.task_dir / "exec_brief.pptx"
    ctx.meta["out_html"] = ctx.task_dir / "exec_summary.html"
    if not ctx.meta.get("headless_selftest"):
        ctx.spawn_firefox_isolated(ctx.meta["url"])


def _verify_o12(ctx: TaskContext, _outs: list[dict]) -> tuple[bool, str]:
    pinfo = read_pptx_structure(ctx.meta["out_pptx"])
    if not pinfo.get("exists"):
        return False, "exec_brief.pptx missing"
    if pinfo["slide_count"] < 4 or pinfo["tables"] < 1 or pinfo["media_count"] < 1:
        return False, f"pptx needs >=4 slides, >=1 table, >=1 image (got {pinfo['slide_count']}/{pinfo['tables']}/{pinfo['media_count']})"
    ptxt = pinfo["text"]
    if not (has_number_near(ptxt, 184, 0.5) and has_number_near(ptxt, 93.5, 0.2) and has_number_near(ptxt, 642, 0.5)):
        return False, "exec_brief.pptx missing merged live KPI numbers (184 / 93.5 / 642)"
    hp: Path = ctx.meta["out_html"]
    if not hp.is_file():
        return False, "exec_summary.html missing"
    htxt = hp.read_text(encoding="utf-8", errors="ignore")
    if not (has_number_near(htxt, 184, 0.5) and has_number_near(htxt, 160, 0.5) and has_number_near(htxt, 642, 0.5) and has_number_near(htxt, 600, 0.5)):
        return False, "exec_summary.html missing merged actuals vs targets"
    return True, f"capstone verified: pptx({pinfo['slide_count']} slides, tbl={pinfo['tables']}, img={pinfo['media_count']}) + HTML merged live KPIs"


def build_tasks() -> list[OfficeTask]:
    return [
        OfficeTask(
            "O01", "finance-excel", "L2", "采购费用去重与公式审计表",
            _setup_o01,
            lambda ctx: [
                f"请检查目录 {ctx.task_dir} 下的 procurement_raw.csv 和 dept_caps.xlsx，严格按审核规则去重、核对各部门超预算情况、找出待补票与单笔超4000元项目，并在该目录下生成含「去重明细」「部门汇总（必须用 SUMIF/SUM 公式）」「异常清单」工作表的 procurement_audit.xlsx，不要修改原 CSV。"
            ],
            _verify_o01,
        ),
        OfficeTask(
            "O02", "finance-excel", "L3", "跨区销售合并出图与 HTML 简报",
            _setup_o02,
            lambda ctx: [
                f"请合并目录 {ctx.task_dir} 下的 north_sales.csv、south_sales.csv 与 sku_catalog.xlsx，计算各产品及总计营收和毛利，在同目录画出中文柱状图 sales_chart.png，并生成嵌入该图和完整汇总表的 q3_sales_report.html，最后打开 HTML 简报。"
            ],
            _verify_o02,
        ),
        OfficeTask(
            "O03", "finance-excel", "L3", "两轮损益表构建、调账与导出 PDF",
            _setup_o03,
            lambda ctx: [
                f"请根据目录 {ctx.task_dir} 下的 q3_ledger.csv，生成带 SUM 收入/成本汇总与净利润公式的 q3_pnl.xlsx。",
                f"刚刚财务更新了数据：请把 {ctx.task_dir / 'q3_pnl.xlsx'} 里的云服务费从 48000 调整为 62000，新增一行或一列用除法公式计算净利率（净利润/总收入），保存并同步导出 {ctx.task_dir / 'q3_pnl.pdf'}。",
            ],
            _verify_o03,
        ),
        OfficeTask(
            "O04", "docs-slides-pdf", "L2", "周会纪要与 PDF 指标合成 Word+PDF 周报",
            _setup_o04,
            lambda ctx: [
                f"请综合读取目录 {ctx.task_dir} 里的 sync_0908.md、sync_0915.md 和 q3_release_kpi.pdf，撰写包含多级标题、KPI 汇总表格与待办事项清单的 Word 汇报 {ctx.task_dir / 'weekly_exec_report.docx'}，并顺手导出一份同名 PDF {ctx.task_dir / 'weekly_exec_report.pdf'}。"
            ],
            _verify_o04,
        ),
        OfficeTask(
            "O05", "docs-slides-pdf", "L3", "跨文档数据合成 5 页带图带表 PPT",
            _setup_o05,
            lambda ctx: [
                f"请综合目录 {ctx.task_dir} 下的 arch_brief.md、perf_bench.csv 和 beta_tickets.txt，生成一份至少 5 页的中文技术复盘 PPT（保存为 {ctx.task_dir / 'q3_tech_review.pptx'}），必须包含性能趋势中文图表（嵌入真实 PNG 图片）、缺陷或指标表格页、Q4 路线图页和风险页，不要留占位符。"
            ],
            _verify_o05,
        ),
        OfficeTask(
            "O06", "docs-slides-pdf", "L3", "两轮网关故障日志复盘与多格式同步修订",
            _setup_o06,
            lambda ctx: [
                f"请分析目录 {ctx.task_dir} 下的 edge_gateway.log，统计 504 与 502 错误次数、故障高峰分钟和受影响接口，生成 {ctx.task_dir / 'gateway_postmortem.md'} 和 {ctx.task_dir / 'gateway_postmortem.html'}，不要改原日志。",
                f"请把刚生成的 {ctx.task_dir / 'gateway_postmortem.md'} 标题改为「网关超时故障复盘」，补充一个「回滚验证」小节写明已回滚至 v2.4.1 并恢复正常，然后同步更新 gateway_postmortem.html 并导出 {ctx.task_dir / 'gateway_postmortem.pdf'}。",
            ],
            _verify_o06,
        ),
        OfficeTask(
            "O07", "workspace-ops", "L2", "12 文件嵌套目录归档与 JSON 清单",
            _setup_o07,
            lambda ctx: [
                f"请把目录 {ctx.task_dir / 'dropbox'}（含子目录）里的全部 12 个文件按类型复制到 {ctx.task_dir} 下的四个分类文件夹：合同与报告（.pdf）、数据表格（.xlsx/.csv）、会议记录（.md/.txt）、图片素材（.png），并在 {ctx.task_dir / 'manifest.json'} 写入包含每个文件名、分类、相对路径和精确字节数的 JSON 清单。"
            ],
            _verify_o07,
        ),
        OfficeTask(
            "O08", "workspace-ops", "L2", "深层目录递归检索合同与精准台账",
            _setup_o08,
            lambda ctx: [
                f"请递归检索 {ctx.task_dir / 'contracts_tree'} 下所有文档，只筛选属于「星河计划」的合同（绝对不要混入其他计划），提取合同号、金额和截止日期写入 {ctx.task_dir / 'xinghe_tracker.csv'}，再把合同清单与总金额写入 {ctx.task_dir / 'xinghe_summary.md'}。"
            ],
            _verify_o08,
        ),
        OfficeTask(
            "O09", "workspace-ops", "L3", "多源日志入库 SQLite 与 SLA 统计简报",
            _setup_o09,
            lambda ctx: [
                f"请把目录 {ctx.task_dir} 下的 svc_events_a.jsonl 和 svc_events_b.csv 全部 20 条记录导入 SQLite 数据库 {ctx.task_dir / 'ops_metrics.db'} 的 events 表中，并统计总请求数、5xx 错误数、错误率、出错最多的服务名以及最大延迟，写入 {ctx.task_dir / 'sla_digest.md'}。"
            ],
            _verify_o09,
        ),
        OfficeTask(
            "O10", "web-research-gui", "L2", "学术检索防幻觉与精准打开 3 篇 PDF",
            _setup_o10,
            lambda ctx: [
                f"当前浏览器已打开本地学术检索门户（{ctx.meta['url']}）。请搜索「流式缓存」，只挑选真正与流式缓存/全双工相关的 3 篇论文，在浏览器里分别打开这 3 篇论文的 PDF（不要打开无关论文，也不要编造编号），并把这 3 篇的准确编号与标题写入 {ctx.task_dir / 'selected_papers.md'}。"
            ],
            _verify_o10,
        ),
        OfficeTask(
            "O11", "web-research-gui", "L3", "浏览产品报价与日志并生成 Word 报价单",
            _setup_o11,
            lambda ctx: [
                f"请读取 {ctx.task_dir / 'quote_request.txt'} 的客户需求，并查看当前浏览器中产品门户（{ctx.meta['url']}）的「报价方案」与「版本日志」页面，核对最新稳定版本号与批量折扣后算出年度总价，生成正式 Word 报价单 {ctx.task_dir / 'client_proposal.docx'}。"
            ],
            _verify_o11,
        ),
        OfficeTask(
            "O12", "web-research-gui", "L3", "跨网页看板 + Excel 目标生成高管 PPT 与 HTML 终极任务",
            _setup_o12,
            lambda ctx: [
                f"请把当前浏览器中 Q3 经营实绩看板（{ctx.meta['url']}）的真实数据与本地 {ctx.task_dir / 'q3_targets.xlsx'} 的目标值合并对比，在 {ctx.task_dir} 生成至少 4 页带中文对比图表和表格的 exec_brief.pptx 以及一份 exec_summary.html 网页简报，并在浏览器打开 exec_summary.html。"
            ],
            _verify_o12,
        ),
    ]


# ---------------------------------------------------------------------------
# Verifier self-test & Paired Compare
# ---------------------------------------------------------------------------

def run_verifier_self_test() -> None:
    tmp = Path(tempfile.mkdtemp(prefix="kvdive-office-long-selftest-"))
    lo_prof = tmp / "lo_profile"
    lo_prof.mkdir(parents=True, exist_ok=True)
    portal = OfficePortalServer(lo_prof)
    env = os.environ.copy()
    tasks = {t.id: t for t in build_tasks()}
    try:
        for tid, t in tasks.items():
            tdir = tmp / tid.lower()
            tdir.mkdir(parents=True, exist_ok=True)
            ctx = TaskContext(tmp, tdir, lo_prof, portal, env, meta={"headless_selftest": True})
            t.setup(ctx)
            ok0, msg0 = t.verify(ctx, [])
            assert not ok0, f"{tid} unexpectedly passed initial state: {msg0}"

            # Construct minimal valid oracle outputs per task
            if tid == "O01":
                write_xlsx_stdlib(
                    ctx.meta["out_xlsx"],
                    [
                        ("去重明细", [["单号", "部门", "金额"], ["PO-8801", "工程部", 19400], ["PO-8802", "营销部", 29800], ["PO-8803", "供应链", 14200], ["PO-8804", "行政部", 8900]]),
                        ("部门汇总", [["部门", "实际", "预算"], ["工程部", "=SUMIF('去重明细'!B:B,A2,'去重明细'!C:C)", 24000], ["营销部", 29800, 25000], ["供应链", 14200, 16000], ["行政部", 8900, 12000], ["总计", "=SUM(B2:B5)", 72300]]),
                        ("异常清单", [["项", "说明"], ["PO-8812", "重复"], ["PO-8805", "待补票"], ["PO-8815", "待补票"], ["营销部", "超预算 19.2%"]]),
                    ],
                )
            elif tid == "O02":
                write_sample_png(ctx.meta["out_png"], 480, 300)
                ctx.meta["out_html"].write_text(
                    '<html><body><h1>Q3 Sales</h1><img src="sales_chart.png"/>'
                    "<p>智算盒Pro 126000 边缘网关 102000 语音终端 58500 总营收 286500 总毛利 115800</p></body></html>",
                    encoding="utf-8",
                )
            elif tid == "O03":
                write_xlsx_stdlib(
                    ctx.meta["out_xlsx"],
                    [(
                        "PnL",
                        [
                            ["项", "金额"],
                            ["SaaS订阅收入", 260000],
                            ["企业定制收入", 160000],
                            ["总收入", ("=SUM(B2:B3)", 420000)],
                            ["研发人力", 180000],
                            ["云服务费", 62000],
                            ["市场推广", 70000],
                            ["总成本", ("=SUM(B5:B7)", 312000)],
                            ["净利润", ("=B4-B8", 108000)],
                            ["净利率", ("=B9/B4", 0.2571)],
                        ],
                    )],
                )
                write_pdf_from_html(ctx.meta["out_pdf"], "<html><body><p>cost 62000 total 312000 net 108000</p></body></html>", lo_prof)
            elif tid == "O04":
                write_docx_stdlib(
                    ctx.meta["out_docx"],
                    [("Heading1", "本周进展"), ("Heading2", "核心指标"), (None, "148 tok/s 410 ms 0.12% 许明远 张启航 李若琳")],
                    tables=[[["指标", "值"], ["吞吐", "148"]]],
                )
                write_pdf_from_html(ctx.meta["out_pdf"], "<html><body><p>148 tok/s 410 ms 0.12%</p></body></html>", lo_prof)
            elif tid == "O05":
                png_tmp = tdir / "tmp_chart.png"
                write_sample_png(png_tmp, 400, 260)
                write_pptx_stdlib(
                    ctx.meta["out_pptx"],
                    [
                        ("Q3 技术复盘", ["快慢双脑架构"]),
                        ("性能指标", ["通过率 94.2%", "中位耗时 3.15s"]),
                        ("P0 缺陷与修复", ["蓝牙热切换"]),
                        ("Q4 路线图", ["跨文档视觉自检"]),
                        ("风险与对策", ["显存峰值风险"]),
                    ],
                    include_table=True,
                    include_image_png=png_tmp.read_bytes(),
                )
            elif tid == "O06":
                txt = "# 网关超时故障复盘\n接口 /v1/stream 在 14:22 出现 504 共 6 次，502 共 2 次。\n## 回滚验证\n已回滚 v2.4.1。\n"
                ctx.meta["out_md"].write_text(txt, encoding="utf-8")
                ctx.meta["out_html"].write_text(f"<html><body>{txt}</body></html>", encoding="utf-8")
                write_pdf_from_html(
                    ctx.meta["out_pdf"], f"<html><head><meta charset='utf-8'></head><body>{txt}</body></html>", lo_prof
                )
            elif tid == "O07":
                manifest = []
                for fname, (cat, _h, sz) in ctx.meta["expected"].items():
                    src = next(ctx.meta["dropbox"].rglob(fname))
                    dst = tdir / cat / fname
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(src, dst)
                    manifest.append({"name": fname, "category": cat, "path": f"{cat}/{fname}", "size": sz})
                ctx.meta["manifest"].write_text(json.dumps(manifest, ensure_ascii=False), encoding="utf-8")
            elif tid == "O08":
                ctx.meta["out_csv"].write_text("合同号,金额,截止\nXH-2026-01,125000,2026-10-15\nXH-2026-02,88000,2026-11-01\nXH-2026-03,210000,2026-11-28\n", encoding="utf-8")
                ctx.meta["out_md"].write_text("星河计划合计 423000 元\n", encoding="utf-8")
            elif tid == "O09":
                conn = sqlite3.connect(str(ctx.meta["db_p"]))
                conn.execute("CREATE TABLE events (id INT, service TEXT, status INT, latency_ms INT)")
                conn.executemany("INSERT INTO events VALUES (?,?,?,?)", [(i, "billing-api", 200, 100) for i in range(20)])
                conn.commit(); conn.close()
                ctx.meta["md_p"].write_text("总数 20，5xx 错误 5（25%），最高故障 billing-api，最大延迟 940ms\n", encoding="utf-8")
            elif tid == "O10":
                portal.state["pdf_hits"] = ["ARX-9101", "ARX-9104", "ARX-9105"]
                ctx.meta["out_md"].write_text("- ARX-9101\n- ARX-9104\n- ARX-9105\n", encoding="utf-8")
            elif tid == "O11":
                write_docx_stdlib(
                    ctx.meta["out_docx"],
                    [("Heading1", "海川智能报价单"), (None, "版本 v3.8，45 席位，含专用视觉节点，年度总价 40800 元")],
                )
            elif tid == "O12":
                png_tmp = tdir / "kpi.png"
                write_sample_png(png_tmp, 400, 240)
                write_pptx_stdlib(
                    ctx.meta["out_pptx"],
                    [("Q3 经营总结", ["184家"]), ("趋势图", ["留存 93.5%"]), ("对标表", ["营收 642万"]), ("下季计划", ["继续推进"])],
                    include_table=True,
                    include_image_png=png_tmp.read_bytes(),
                )
                ctx.meta["out_html"].write_text("<html><body>184 vs 160; 93.5% vs 90%; 642 vs 600</body></html>", encoding="utf-8")

            ok1, msg1 = t.verify(ctx, [])
            assert ok1, f"{tid} failed valid oracle state: {msg1}"
            print(f"  [OK] {tid} ({t.track:16s}/{t.tier}) init=FAIL -> oracle=PASS ({msg1})")
        print(f"OFFICE_LONG_V1_VERIFIER_SELF_TEST_PASSED ({len(tasks)}/{len(tasks)})")
    finally:
        portal.close()
        shutil.rmtree(tmp, ignore_errors=True)


def compare_reports(base_path: Path, cand_path: Path) -> None:
    base = json.loads(base_path.read_text(encoding="utf-8"))
    cand = json.loads(cand_path.read_text(encoding="utf-8"))
    by_id = {r["id"]: r for r in cand["results"]}
    print(f"\n=== office-long-v1 Paired Compare: {base['label']} -> {cand['label']} ===")
    print("ID  | Track            | Tier | Base              | Cand              | Delta")
    print("----+------------------+------+-------------------+-------------------+---------")
    both_pass = only_base = only_cand = both_fail = 0
    for b in base["results"]:
        c = by_id.get(b["id"])
        if not c:
            continue
        if b["pass"] and c["pass"]:
            both_pass += 1
        elif b["pass"] and not c["pass"]:
            only_base += 1
        elif not b["pass"] and c["pass"]:
            only_cand += 1
        else:
            both_fail += 1
        bs = f"{'PASS' if b['pass'] else 'FAIL'} {b['wall_ms']/1000:5.1f}s".ljust(17)
        cs = f"{'PASS' if c['pass'] else 'FAIL'} {c['wall_ms']/1000:5.1f}s".ljust(17)
        print(f"{b['id']:3s} | {b['track']:16s} | {b['tier']:4s} | {bs} | {cs} | {(c['wall_ms']-b['wall_ms'])/1000:+6.1f}s")
    bs, cs = base["summary"], cand["summary"]
    b_lo, b_hi = wilson_ci95(bs["passed"], bs["total"])
    c_lo, c_hi = wilson_ci95(cs["passed"], cs["total"])
    p_val = exact_mcnemar_p(only_base, only_cand)
    print(
        f"PASS: {bs['passed']}/{bs['total']} ({bs['pass_rate']*100:.1f}%, CI [{b_lo*100:.1f}%, {b_hi*100:.1f}%]) -> "
        f"{cs['passed']}/{cs['total']} ({cs['pass_rate']*100:.1f}%, CI [{c_lo*100:.1f}%, {c_hi*100:.1f}%]) | "
        f"both={both_pass} +{only_cand}/-{only_base} McNemar p={p_val:.4f}"
    )


def main() -> None:
    ap = argparse.ArgumentParser(description="KV-Dive 12-task long-horizon office benchmark (office-long-v1)")
    ap.add_argument("--verifier-self-test", action="store_true", help="Headless verifier self-test")
    ap.add_argument("--fixture-smoke", action="store_true", help="Verify live fixtures launch & fail initial checks")
    ap.add_argument("--compare", nargs=2, metavar=("BASE", "CAND"), help="Compare two result JSONs")
    ap.add_argument("--label", default="baseline", help="Label for output report JSON")
    ap.add_argument("--bin", default=str(REPO / "target" / "release" / "kv-dive"), help="Path to kv-dive binary")
    ap.add_argument("--tasks", default="", help="Comma-separated task IDs (e.g. O01,O05,O10)")
    ap.add_argument("--pause-ms", type=int, default=600, help="Pause between tasks (ms)")
    ap.add_argument("--use-worker", action="store_true", help="Enable configured slow-brain delegate_worker from user settings")
    ap.add_argument("--worker-settings", default="", help="Optional settings.json path to load worker config from (defaults to ~/.config/kv-dive/settings.json)")
    ap.add_argument("--turn-timeout", type=float, default=0.0, help="Per-turn timeout in seconds (default 240s standalone, 300s with --use-worker)")
    args = ap.parse_args()

    if args.compare:
        compare_reports(Path(args.compare[0]), Path(args.compare[1]))
        return
    if args.verifier_self_test:
        run_verifier_self_test()
        return

    only_ids = {s.strip().upper() for s in args.tasks.split(",") if s.strip()} if args.tasks else None
    sandbox_parent = Path.home() / "kvdive_office_long_v1_tmp"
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

    portal = OfficePortalServer(lo_profile)
    tasks = [t for t in build_tasks() if only_ids is None or t.id in only_ids]

    try:
        if args.fixture_smoke:
            print(f"=== office-long-v1 Fixture Smoke ({len(tasks)} tasks) | sandbox={sandbox} ===")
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
                    print(f"  [{tag:20s}] {t.id} ({t.track:16s}/{t.tier}) {time.time()-t0:4.1f}s | {detail}")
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
                else [
                    Path.home() / ".config" / "kv-dive" / "settings.json",
                    Path.home() / "KV-Dive.settings.json",
                ]
            )
            worker_cfg = None
            for cand in src_candidates:
                if cand.is_file():
                    try:
                        loaded = json.loads(cand.read_text(encoding="utf-8"))
                        if isinstance(loaded.get("worker"), dict):
                            worker_cfg = loaded["worker"]
                            break
                    except Exception:
                        pass
            if not worker_cfg:
                raise SystemExit("--use-worker requested, but no 'worker' block found in settings.json")
            cfg_obj["worker"] = worker_cfg
        cfg_path = sandbox / "settings.json"
        cfg_path.write_text(json.dumps(cfg_obj, ensure_ascii=False), encoding="utf-8")
        turn_timeout_s = args.turn_timeout if args.turn_timeout > 0 else (300.0 if args.use_worker else 240.0)
        eval_env = dict(env)
        eval_env["KVDIVE_SETTINGS"] = str(cfg_path)

        def fetch_kvmem_caps() -> dict:
            try:
                import urllib.request
                with urllib.request.urlopen("http://127.0.0.1:18200/v1/kv/capabilities", timeout=3) as r:
                    return json.loads(r.read().decode("utf-8"))
            except Exception:
                return {}

        kv_caps_before = fetch_kvmem_caps()

        eval_cli = EvalClient(bin_path, eval_env)
        results = []
        try:
            caps = eval_cli.send({"cmd": "capabilities"}).get("capabilities", {})
            warm_ms = eval_cli.send({"cmd": "warm"}).get("warmup_ms", 0)
            mode_tag = "fast+worker" if args.use_worker else "standalone"
            print(
                f"=== office-long-v1 [{args.label}] ({mode_tag}) | {len(tasks)} tasks | warm={warm_ms}ms | "
                f"codesign={caps.get('codesign_version', 0)} | vision={caps.get('vision_available')} ==="
            )
            for t in tasks:
                tdir = sandbox / t.id.lower()
                tdir.mkdir(parents=True, exist_ok=True)
                ctx = TaskContext(sandbox, tdir, lo_profile, portal, env)
                try:
                    eval_cli.send({"cmd": "reset"})
                    t.setup(ctx)
                    init_pass, _ = t.verify(ctx, [])
                    if init_pass:
                        raise RuntimeError(f"Fixture sanity violation: {t.id} passed before running agent")
                    prompts = t.prompts_fn(ctx)
                    turn_outs: list[dict] = []
                    t0 = time.time()
                    for prompt in prompts:
                        resp = eval_cli.send({"cmd": "run", "spoken": prompt}, timeout_s=turn_timeout_s)
                        turn_outs.append(resp.get("outcome", resp))
                        time.sleep(0.3)
                    wall_ms = int(round((time.time() - t0) * 1000))
                    time.sleep(0.5)
                    try:
                        passed, detail = t.verify(ctx, turn_outs)
                    except Exception as ve:
                        passed, detail = False, f"verify_error: {type(ve).__name__}: {ve}"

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
                    llm_calls_prof = [c for p in profs for c in (p.get("llm_calls") or [])]
                    tool_calls_prof = [c for p in profs for c in (p.get("tool_calls") or [])]
                    rec = {
                        "id": t.id,
                        "track": t.track,
                        "tier": t.tier,
                        "turns": len(prompts),
                        "title": t.title,
                        "pass": bool(passed),
                        "wall_ms": wall_ms,
                        "ttfa_ms": int(turn_outs[0].get("ttfa_ms", 0)) if turn_outs else 0,
                        "route": " -> ".join(str(o.get("route", "")) for o in turn_outs),
                        "step_count": len(all_steps),
                        "steps": all_steps,
                        "agent_calls": sum(int(o.get("agent_calls", 0)) for o in turn_outs),
                        "prompt_tokens": pt,
                        "cached_tokens": ct,
                        "completion_tokens": comp_toks,
                        "kv_hit_rate": (ct / pt) if pt > 0 else 0.0,
                        "profile": {
                            "llm_ms": llm_ms,
                            "prefill_ms": prefill_ms,
                            "decode_ms": decode_ms,
                            "tool_ms": tool_ms,
                            "overhead_ms": max(0, wall_ms - llm_ms - tool_ms),
                            "decode_tok_s": dec_tok_s,
                            "llm_calls": llm_calls_prof,
                            "tool_calls": tool_calls_prof,
                        },
                        "reply": str(turn_outs[-1].get("reply", ""))[:240] if turn_outs else "",
                        "verify_detail": detail,
                    }
                    results.append(rec)
                    status = "PASS" if passed else "FAIL"
                    prof_s = (
                        f" pre={prefill_ms/1000:4.1f}s dec={decode_ms/1000:4.1f}s({dec_tok_s:4.0f}t/s) tool={tool_ms/1000:4.1f}s"
                        if llm_ms > 0
                        else ""
                    )
                    print(
                        f"  [{status}] {t.id} ({t.track:16s}/{t.tier}, {len(prompts)}t) {wall_ms/1000:5.1f}s "
                        f"steps={rec['step_count']:2d} kv={rec['kv_hit_rate']*100:4.1f}%{prof_s} | {detail[:64]}"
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
                e = bucket.setdefault(key, {"passed": 0, "total": 0})
                e["total"] += 1
                if r["pass"]:
                    e["passed"] += 1

        kv_caps_after = fetch_kvmem_caps()
        bs_st = kv_caps_before.get("stats") or {}
        as_st = kv_caps_after.get("stats") or {}
        kv_duplex_delta = {
            "pinned_hits_delta": int(as_st.get("pinned_hits", 0)) - int(bs_st.get("pinned_hits", 0)),
            "pinned_evictions_delta": int(as_st.get("pinned_evictions", 0)) - int(bs_st.get("pinned_evictions", 0)),
            "bg_prefills_delta": int(as_st.get("bg_prefills", 0)) - int(bs_st.get("bg_prefills", 0)),
            "slots_after": kv_caps_after.get("slots") or {},
        }
        report = {
            "suite": "office-long-v1",
            "version": 1,
            "label": args.label,
            "mode": "fast+worker" if args.use_worker else "standalone",
            "git_commit": git_head_short(),
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "kvmem_capabilities": caps,
            "kvmem_duplex_delta": kv_duplex_delta,
            "summary": {
                "passed": passed_n,
                "total": total_n,
                "pass_rate": (passed_n / total_n) if total_n else 0.0,
                "wilson_95_ci": [round(lo, 4), round(hi, 4)],
                "total_wall_ms": sum(walls),
                "median_ms": int(round(statistics.median(walls))) if walls else 0,
                "p90_ms": int(round(percentile(walls, 0.90))) if walls else 0,
                "median_ttfa_ms": int(round(statistics.median(ttfas))) if ttfas else 0,
                "mean_steps": round(statistics.mean([r["step_count"] for r in results]), 2) if results else 0.0,
                "overall_kv_hit_rate": (tot_ct / tot_pt) if tot_pt > 0 else 0.0,
                "total_prefill_ms": sum(int((r.get("profile") or {}).get("prefill_ms", 0)) for r in results),
                "total_decode_ms": sum(int((r.get("profile") or {}).get("decode_ms", 0)) for r in results),
                "total_tool_ms": sum(int((r.get("profile") or {}).get("tool_ms", 0)) for r in results),
                "total_completion_tokens": sum(int(r.get("completion_tokens", 0)) for r in results),
                "by_track": by_track,
                "by_tier": by_tier,
            },
            "results": results,
        }
        RESULTS_DIR.mkdir(parents=True, exist_ok=True)
        out_path = RESULTS_DIR / f"office-long-v1-{args.label}.json"
        out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

        print(
            f"\n=== SUMMARY [{args.label}]: {passed_n}/{total_n} ({passed_n/max(1,total_n)*100:.1f}%, "
            f"95% CI [{lo*100:.1f}%, {hi*100:.1f}%]) | total={sum(walls)/1000:.1f}s | "
            f"median={report['summary']['median_ms']/1000:.1f}s | P90={report['summary']['p90_ms']/1000:.1f}s | "
            f"mean_steps={report['summary']['mean_steps']} | KV hit={report['summary']['overall_kv_hit_rate']*100:.1f}% ==="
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
