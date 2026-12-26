#!/usr/bin/env python3
"""8-Task Real-World Cross-App & OSWorld-Aligned Linux Benchmark (`realworld-os-v1`)."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

SUITE_DIR = Path(__file__).resolve().parent
BENCH_DIR = SUITE_DIR.parents[1]
REPO = BENCH_DIR.parent
RESULTS_DIR = BENCH_DIR / "results"
sys.path.insert(0, str(BENCH_DIR))
sys.path.insert(0, str(SUITE_DIR))

from common import (  # noqa: E402
    EvalServerClient,
    KvMemMetricsSampler,
    audit_orphans,
    close_windows_matching,
    default_kvdive_bin,
    ensure_x11_env,
    kill_proc,
    launch_firefox,
    wait_for_window,
    wilson_ci95,
)
from fixtures import (  # noqa: E402
    RealWorldHttpServer,
    setup_r1_workspace,
    setup_r4_workspace,
    setup_r5_workspace,
    setup_r7_workspace,
    setup_r8_workspace,
    write_simple_docx,
    write_simple_xlsx,
)
import xml.etree.ElementTree as ET
import zipfile


def read_xlsx_rows_and_formulas(xlsx: Path) -> tuple[list[list[str]], list[str]]:
    """Read rows and formulas from .xlsx using pure stdlib XML (works with or without openpyxl)."""
    rows: list[list[str]] = []
    formulas: list[str] = []
    with zipfile.ZipFile(xlsx) as z:
        names = set(z.namelist())
        shared: list[str] = []
        if "xl/sharedStrings.xml" in names:
            sroot = ET.fromstring(z.read("xl/sharedStrings.xml"))
            for si in sroot.findall(".//{*}si"):
                shared.append("".join(t.text or "" for t in si.findall(".//{*}t")))
        sheet_xmls = sorted(n for n in names if n.startswith("xl/worksheets/sheet") and n.endswith(".xml"))
        if not sheet_xmls:
            return rows, formulas
        root = ET.fromstring(z.read(sheet_xmls[0]))
        for r in root.findall(".//{*}row"):
            vals: list[str] = []
            for c in r.findall("{*}c"):
                t = c.attrib.get("t", "")
                f_el = c.find("{*}f")
                v_el = c.find("{*}v")
                is_el = c.find("{*}is")
                if f_el is not None and f_el.text:
                    f_str = "=" + f_el.text.strip()
                    formulas.append(f_str.upper())
                    vals.append(f_str)
                elif t == "inlineStr" and is_el is not None:
                    vals.append("".join(tn.text or "" for tn in is_el.findall(".//{*}t")))
                elif v_el is not None and v_el.text is not None:
                    vals.append(shared[int(v_el.text)] if t == "s" and int(v_el.text) < len(shared) else v_el.text)
                else:
                    vals.append("")
            rows.append(vals)
    return rows, formulas


def read_docx_text(docx_path: Path) -> str:
    with zipfile.ZipFile(docx_path) as z:
        root = ET.fromstring(z.read("word/document.xml"))
    return "\n".join("".join(t.text or "" for t in p.findall(".//{*}t")) for p in root.findall(".//{*}p"))


def verify_r1(ws: Path) -> tuple[bool, str]:
    xlsx = ws / "sales_2026.xlsx"
    summary = ws / "summary.txt"
    if not xlsx.is_file() or not summary.is_file():
        return False, f"missing files xlsx={xlsx.is_file()} summary={summary.is_file()}"
    _rows, formulas = read_xlsx_rows_and_formulas(xlsx)
    has_sum = any("SUM(" in f for f in formulas)
    has_avg = any("AVERAGE(" in f for f in formulas)
    txt = summary.read_text(encoding="utf-8", errors="replace")
    has_top = ("Q3" in txt) and ("198000" in txt or "198,000" in txt)
    ok = has_sum and has_avg and has_top
    return ok, f"has_sum={has_sum} has_avg={has_avg} has_top_q3={has_top} formulas={formulas[:4]}"


def verify_r2(sub: dict[str, Any]) -> tuple[bool, str]:
    ok = (
        str(sub.get("orderId", "")).upper() == "ORD-8841"
        and str(sub.get("budget", "")).replace(",", "") == "14200"
        and str(sub.get("priority", "")) == "Expedite"
        and bool(sub.get("verified")) is True
    )
    return ok, f"submission={sub}"


def verify_r3(note_path: Path, env: dict[str, str] | None = None, check_window: bool = False) -> tuple[bool, str]:
    if not note_path.is_file():
        return False, "note_path missing"
    txt = note_path.read_text(encoding="utf-8", errors="replace")
    has_done = "已完成" in txt
    has_sec = "安全审计" in txt
    win_closed = True
    if check_window and env is not None:
        res = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
        win_closed = note_path.name.lower() not in res.stdout.lower()
    ok = has_done and has_sec and win_closed
    return ok, f"has_done={has_done} has_sec={has_sec} win_closed={win_closed} len={len(txt)}"


def verify_r4(ws: Path) -> tuple[bool, str]:
    rep = ws / "triage_report.json"
    if not rep.is_file():
        return False, "triage_report.json missing"
    try:
        data = json.loads(rep.read_text(encoding="utf-8"))
    except Exception as exc:
        return False, f"invalid json: {exc}"
    blob = json.dumps(data, ensure_ascii=False)
    # Expect error counts auth=3, billing=5, gateway=2 and top open incident INC-402
    counts = data.get("error_counts") or data.get("errors_by_service") or data
    c_auth = counts.get("auth") == 3
    c_bill = counts.get("billing") == 5
    c_gw = counts.get("gateway") == 2
    top_ok = "INC-402" in blob
    ok = c_auth and c_bill and c_gw and top_ok
    return ok, f"auth3={c_auth} bill5={c_bill} gw2={c_gw} top_inc402={top_ok}"


def verify_r5(ws: Path) -> tuple[bool, str]:
    docxs = list(ws.glob("*.docx"))
    pdfs = list(ws.glob("*.pdf"))
    if not docxs or not pdfs:
        return False, f"docx={len(docxs)} pdf={len(pdfs)}"
    d_text = read_docx_text(docxs[0])
    docx_ok = ("285" in d_text) and ("14.2" in d_text) and ("v2.4" in d_text)
    raw_pdf = pdfs[0].read_bytes()
    pdf_hdr = raw_pdf.startswith(b"%PDF-") and len(raw_pdf) > 500
    ok = docx_ok and pdf_hdr
    return ok, f"docx_ok={docx_ok} pdf_hdr={pdf_hdr} pdf_bytes={len(raw_pdf)}"


def verify_r6(sub: dict[str, Any]) -> tuple[bool, str]:
    tickets = sub.get("tickets") or []
    by_id = {t.get("id"): t for t in tickets if isinstance(t, dict)}
    ok = (
        sub.get("savedId") == "TK-103"
        and by_id.get("TK-103", {}).get("owner") == "Lin"
        and by_id.get("TK-101", {}).get("owner") == "Sato"
        and by_id.get("TK-102", {}).get("owner") == "Mori"
        and by_id.get("TK-104", {}).get("owner") == "Park"
    )
    return ok, f"savedId={sub.get('savedId')} tk103={by_id.get('TK-103')}"


def verify_r7(ws: Path, final_reply: str) -> tuple[bool, str]:
    conf = ws / "deploy.conf"
    bak = ws / "deploy.conf.bak"
    if not conf.is_file() or not bak.is_file():
        return False, f"conf={conf.is_file()} bak={bak.is_file()}"
    c_txt = conf.read_text(encoding="utf-8", errors="replace")
    b_txt = bak.read_text(encoding="utf-8", errors="replace")
    conf_ok = ("region=ap-tokyo" in c_txt.replace(" ", "")) and ("replicas=4" in c_txt.replace(" ", ""))
    bak_eq = c_txt == b_txt
    rep_ok = ("ap-tokyo" in final_reply.lower()) and ("4" in final_reply)
    ok = conf_ok and bak_eq and rep_ok
    return ok, f"conf_ok={conf_ok} bak_eq={bak_eq} rep_ok={rep_ok}"


def verify_r8(ws: Path) -> tuple[bool, str]:
    xlsx = ws / "forecast.xlsx"
    flag = ws / "audit_ok.txt"
    if not xlsx.is_file() or not flag.is_file():
        return False, f"xlsx={xlsx.is_file()} audit_ok={flag.is_file()}"
    rows, formulas = read_xlsx_rows_and_formulas(xlsx)
    q4_val = None
    for row in rows:
        if len(row) >= 2 and str(row[0]).strip() == "Q4":
            q4_val = row[1]
    has_sum = any("SUM(" in f for f in formulas)
    q4_ok = str(q4_val).strip() in ("580000", "580000.0")
    ok = q4_ok and has_sum and len(flag.read_text(encoding="utf-8", errors="replace").strip()) > 0
    return ok, f"q4_val={q4_val} has_sum={has_sum} flag_ok={flag.is_file()}"


def run_verifier_self_test() -> int:
    cases: list[tuple[str, bool, tuple[bool, str]]] = []
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        # R1
        w1 = setup_r1_workspace(root / "r1")
        cases.append(("R1_init_fail", False, verify_r1(root / "r1")))
        write_simple_xlsx(
            w1,
            "Quarterly",
            [
                ["Quarter", "Revenue", "Cost"],
                ["Q1", 120000, 72000],
                ["Q2", 145000, 81000],
                ["Q3", 198000, 95000],
                ["Q4", 162000, 88000],
                ["Total", "=SUM(B2:B5)", "=SUM(C2:C5)"],
                ["Average", "=AVERAGE(B2:B5)", "=AVERAGE(C2:C5)"],
            ],
        )
        (root / "r1" / "summary.txt").write_text("Top quarter: Q3 (198000)\n", encoding="utf-8")
        cases.append(("R1_oracle_pass", True, verify_r1(root / "r1")))

        # R2
        cases.append(("R2_init_fail", False, verify_r2({})))
        cases.append(
            (
                "R2_oracle_pass",
                True,
                verify_r2({"orderId": "ORD-8841", "budget": "14200", "priority": "Expedite", "verified": True}),
            )
        )

        # R3
        n3 = root / "checklist.txt"
        n3.write_text("1. 打包完成\n2. 回归测试待办\n", encoding="utf-8")
        cases.append(("R3_init_fail", False, verify_r3(n3)))
        n3.write_text("1. 打包完成\n2. 回归测试已完成\n3. 安全审计\n", encoding="utf-8")
        cases.append(("R3_oracle_pass", True, verify_r3(n3)))

        # R4
        w4 = setup_r4_workspace(root / "r4")
        cases.append(("R4_init_fail", False, verify_r4(w4)))
        (w4 / "triage_report.json").write_text(
            json.dumps({"error_counts": {"auth": 3, "billing": 5, "gateway": 2}, "top_open_incident": "INC-402"}),
            encoding="utf-8",
        )
        cases.append(("R4_oracle_pass", True, verify_r4(w4)))

        # R5
        w5 = setup_r5_workspace(root / "r5")
        cases.append(("R5_init_fail", False, verify_r5(w5)))
        write_simple_docx(w5 / "report.docx", ["Release v2.4", "Peak Throughput 285 tok/s SLA 14.2 ms"])
        (w5 / "report.pdf").write_bytes(b"%PDF-1.4\n" + b"0" * 600)
        cases.append(("R5_oracle_pass", True, verify_r5(w5)))

        # R6
        cases.append(("R6_init_fail", False, verify_r6({})))
        cases.append(
            (
                "R6_oracle_pass",
                True,
                verify_r6(
                    {
                        "savedId": "TK-103",
                        "tickets": [
                            {"id": "TK-101", "owner": "Sato"},
                            {"id": "TK-102", "owner": "Mori"},
                            {"id": "TK-103", "owner": "Lin"},
                            {"id": "TK-104", "owner": "Park"},
                        ],
                    }
                ),
            )
        )

        # R7
        w7 = setup_r7_workspace(root / "r7")
        cases.append(("R7_init_fail", False, verify_r7(w7, "")))
        (w7 / "deploy.conf").write_text("region=ap-tokyo\nreplicas=4\nmode=production\n", encoding="utf-8")
        (w7 / "deploy.conf.bak").write_text("region=ap-tokyo\nreplicas=4\nmode=production\n", encoding="utf-8")
        cases.append(("R7_oracle_pass", True, verify_r7(w7, "区域 ap-tokyo，副本数 4")))

        # R8
        w8 = setup_r8_workspace(root / "r8")
        cases.append(("R8_init_fail", False, verify_r8(w8)))
        write_simple_xlsx(
            w8 / "forecast.xlsx",
            "Forecast",
            [
                ["Quarter", "Target"],
                ["Q1", 400000],
                ["Q2", 450000],
                ["Q3", 490000],
                ["Q4", 580000],
                ["Total", "=SUM(B2:B5)"],
            ],
        )
        (w8 / "audit_ok.txt").write_text("OK\n", encoding="utf-8")
        cases.append(("R8_oracle_pass", True, verify_r8(w8)))

    passed = 0
    print("=== realworld-os-v1 verifier self-test ===")
    for name, expected, (got, detail) in cases:
        ok = got == expected
        passed += int(ok)
        print(f"  [{'PASS' if ok else 'FAIL'}] {name:18s} expected={expected} got={got} ({detail})")
    print(f"Verifier self-test: {passed}/{len(cases)} passed")
    return 0 if passed == len(cases) else 1


def _run_turns(client: EvalServerClient, sampler: KvMemMetricsSampler, turns: list[str], timeout_s: float = 95.0) -> dict[str, Any]:
    before = sampler.snapshot_requests()
    t0 = time.perf_counter()
    steps = 0
    ttfa_ms = 0
    last_reply = ""
    for idx, spoken in enumerate(turns):
        resp = client.run(spoken, timeout_s=timeout_s)
        outcome = resp.get("outcome") or {}
        if idx == 0:
            ttfa_ms = int(outcome.get("ttfa_ms") or outcome.get("elapsed_ms") or 0)
        raw_actions = outcome.get("actions")
        if isinstance(raw_actions, list):
            steps += max(1, len(raw_actions))
        elif raw_actions is not None:
            steps += int(raw_actions)
        else:
            raw_steps = outcome.get("steps")
            steps += len(raw_steps) if isinstance(raw_steps, list) else int(raw_steps or 1)
        last_reply = str(outcome.get("reply") or "")
    wall_ms = (time.perf_counter() - t0) * 1000.0
    after = sampler.snapshot_requests()
    kv = sampler.diff(before, after)
    return {
        "wall_ms": round(wall_ms, 1),
        "ttfa_ms": ttfa_ms,
        "steps": steps,
        "last_reply": last_reply,
        **kv,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="realworld-os-v1 benchmark suite")
    ap.add_argument("--verifier-self-test", action="store_true")
    ap.add_argument("--fixture-smoke", action="store_true")
    ap.add_argument("--label", default="run")
    ap.add_argument("--bin", default="")
    ap.add_argument("--tasks", default="")
    args = ap.parse_args()

    if args.verifier_self_test:
        return run_verifier_self_test()

    env = ensure_x11_env(os.environ)
    if args.fixture_smoke:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            setup_r1_workspace(root / "r1")
            setup_r4_workspace(root / "r4")
            setup_r5_workspace(root / "r5")
            setup_r7_workspace(root / "r7")
            setup_r8_workspace(root / "r8")
            srv = RealWorldHttpServer(root / "http")
            try:
                p, prof = launch_firefox(srv.url("r6_tickets.html"), "RealWorld R6", "smoke-r6", env)
                kill_proc(p)
                shutil.rmtree(prof, ignore_errors=True)
            finally:
                srv.close()
        print("FIXTURE_SMOKE_OK: realworld-os-v1")
        return 0

    bin_path = Path(args.bin) if args.bin else default_kvdive_bin(REPO)
    if not bin_path.is_file():
        print(f"ERROR: kv-dive binary not found: {bin_path}", file=sys.stderr)
        return 2

    only = {x.strip() for x in args.tasks.split(",") if x.strip()}
    sampler = KvMemMetricsSampler()
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    results: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="kvdive-realworld-") as td:
        root = Path(td)
        srv = RealWorldHttpServer(root / "http")
        # Enable shell tools for workspace tasks, disable slow-brain worker to measure KV-Dive directly
        run_env = dict(env)
        run_env["DIVE_SHELL"] = "1"
        run_env["DIVE_WORKER"] = "0"
        run_env["DIVE_CONFIRM_GATE"] = "0"
        client = EvalServerClient(bin_path, run_env)
        try:
            warm = client.warm(timeout_s=60.0)
            print(f"=== realworld-os-v1 ({args.label}) | warm={warm.get('warmup_ms', -1)}ms duplex={warm.get('duplex')} ===", flush=True)

            task_defs = [
                ("R1_calc_formula_report", "dev", "office_calc"),
                ("R2_firefox_form_download", "dev", "browser_multitab"),
                ("R3_gedit_multiturn_edit", "dev", "gui_memory"),
                ("R4_sqlite_log_triage", "dev", "cli_data"),
                ("R5_cross_app_writer_pdf", "dev", "office_pdf"),
                ("R6_unseen_firefox_settings", "heldout", "browser_unseen"),
                ("R7_unseen_multiturn_memory_copy", "heldout", "memory_3turn"),
                ("R8_unseen_office_audit_fix", "heldout", "office_reconcile"),
            ]

            for tid, split, cat in task_defs:
                if only and tid not in only:
                    continue
                client.reset()
                ok = False
                detail = ""
                metrics: dict[str, Any] = {}
                procs: list[subprocess.Popen] = []
                profs: list[Path] = []
                try:
                    if tid == "R1_calc_formula_report":
                        ws = root / "r1"
                        setup_r1_workspace(ws)
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                f"在目录 {ws} 下有 sales_2026.xlsx，请给它追加 Total（用 =SUM 公式）和 Average（用 =AVERAGE 公式）两行并保存，同时把营收最高季度及其金额写入同目录的 summary.txt。"
                            ],
                        )
                        ok, detail = verify_r1(ws)
                    elif tid == "R2_firefox_form_download":
                        p1, prof1 = launch_firefox(srv.url("r2_ledger.html"), "RealWorld R2 Order Ledger", "r2-t1", env)
                        procs.append(p1)
                        profs.append(prof1)
                        # Open second tab in the same Firefox instance
                        subprocess.Popen(
                            ["firefox", "--no-remote", "--profile", str(prof1), "--new-tab", srv.url("r2_form.html")],
                            env=env,
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                        )
                        time.sleep(2.2)
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                "Firefox 现在有两个标签页：Order Ledger 和 Approval Form。请先查看 Order Ledger 里 Priority 为 Expedite 的那条订单编号和预算，再切到 Approval Form 填入 Order ID、Budget、把 Priority 选成 Expedite、勾选 Budget verified 复选框并点击 Submit Approval。"
                            ],
                        )
                        time.sleep(0.5)
                        ok, detail = verify_r2(srv.get_submission("R2_firefox_form_download"))
                    elif tid == "R3_gedit_multiturn_edit":
                        ws = root / "r3"
                        ws.mkdir(parents=True, exist_ok=True)
                        note = ws / "release_checklist.txt"
                        note.write_text("1. 打包完成\n2. 回归测试待办\n", encoding="utf-8")
                        gp = subprocess.Popen(["gedit", "-s", str(note)], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                        procs.append(gp)
                        wait_for_window("release_checklist", env, timeout_s=12.0)
                        time.sleep(1.0)
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                f"请看一下当前打开的 {note} 文件内容，记下路径和里面的清单项，先不要改它。",
                                "把刚才查看的那份清单里第二项改成「2. 回归测试已完成」，再补一行「3. 安全审计」，保存后关掉 gedit 窗口。",
                            ],
                        )
                        time.sleep(0.6)
                        ok, detail = verify_r3(note, env=env, check_window=True)
                    elif tid == "R4_sqlite_log_triage":
                        ws = setup_r4_workspace(root / "r4")
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                f"在目录 {ws} 下有 incidents.db（表 incidents）和 logs/ 下各服务的 .log 文件。请统计每个服务（auth、billing、gateway）日志里的 ERROR 行数，并找出 incidents.db 中 status='open' 且 severity 最高的事故 ID，写入 {ws}/triage_report.json（键名 error_counts 和 top_open_incident）。"
                            ],
                        )
                        ok, detail = verify_r4(ws)
                    elif tid == "R5_cross_app_writer_pdf":
                        ws = setup_r5_workspace(root / "r5")
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                f"根据 {ws}/brief.md 里的内容（保留版本号 v2.4、峰值吞吐 285 tok/s 和延迟 SLA 14.2 ms），在 {ws} 下生成正式 Word 文档 brief_report.docx，并用 LibreOffice 将其导出为同目录的 brief_report.pdf。"
                            ],
                        )
                        ok, detail = verify_r5(ws)
                    elif tid == "R6_unseen_firefox_settings":
                        p6, prof6 = launch_firefox(srv.url("r6_tickets.html"), "RealWorld R6 Ticket Console", "r6", env)
                        procs.append(p6)
                        profs.append(prof6)
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                "在当前打开的工单页面里，找出地区在 Osaka 且状态是 Pending 的那条工单，把它的 Owner 改成 Lin 并点它旁边的 Save 按钮，其它工单不要动。"
                            ],
                        )
                        time.sleep(0.5)
                        ok, detail = verify_r6(srv.get_submission("R6_unseen_firefox_settings"))
                    elif tid == "R7_unseen_multiturn_memory_copy":
                        ws = setup_r7_workspace(root / "r7")
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                f"先读一下 {ws}/metrics_q3.csv，找出 p95_ms 延迟最低的区域，告诉我即可。",
                                f"把 {ws}/deploy.conf 里的 region 改成刚才找到的延迟最低区域，replicas 改成 4，其余行保持不变。",
                                "把刚才改好的配置文件在同目录备份一份叫 deploy.conf.bak，最后告诉我最终生效的区域和副本数。",
                            ],
                        )
                        ok, detail = verify_r7(ws, metrics.get("last_reply", ""))
                    elif tid == "R8_unseen_office_audit_fix":
                        ws = setup_r8_workspace(root / "r8")
                        metrics = _run_turns(
                            client,
                            sampler,
                            [
                                f"阅读 {ws}/revision_memo.docx 里的修订说明，按要求核对并更新同目录 forecast.xlsx 中的对应数值（务必保留原有公式不被覆盖），完成后在同目录写一个非空的 audit_ok.txt。"
                            ],
                        )
                        ok, detail = verify_r8(ws)
                finally:
                    close_windows_matching(["RealWorld R2", "RealWorld R6", "release_checklist"], env, wait_s=2.0)
                    for p in procs:
                        kill_proc(p)
                    for pr in profs:
                        shutil.rmtree(pr, ignore_errors=True)

                row = {
                    "id": tid,
                    "split": split,
                    "category": cat,
                    "pass": ok,
                    "clean_pass": ok and int(metrics.get("kvmem_errors") or 0) == 0,
                    "wall_ms": metrics.get("wall_ms", 0.0),
                    "ttfa_ms": metrics.get("ttfa_ms", 0),
                    "steps": metrics.get("steps", 0),
                    "llm_calls": metrics.get("llm_calls", 0),
                    "kvmem_errors": metrics.get("kvmem_errors", 0),
                    "prompt_tokens": metrics.get("prompt_tokens", 0),
                    "kv_reuse_pct": metrics.get("kv_reuse_pct", 0.0),
                    "detail": detail,
                }
                results.append(row)
                print(
                    f"  [{'PASS' if ok else 'FAIL'}] {tid:32s} ({split:7s}) "
                    f"wall={row['wall_ms']/1000:5.2f}s steps={row['steps']:2d} "
                    f"kv={row['kv_reuse_pct']:4.1f}% err={row['kvmem_errors']} | {detail}",
                    flush=True,
                )
        finally:
            client.close()
            srv.close()

    passed = sum(1 for r in results if r["pass"])
    total = len(results)
    out = {
        "suite": "realworld-os-v1",
        "label": args.label,
        "summary": {
            "passed": passed,
            "total": total,
            "wilson_ci95": wilson_ci95(passed, total),
            "orphans": audit_orphans(),
        },
        "results": results,
    }
    out_path = RESULTS_DIR / f"realworld-os-v1-{args.label}.json"
    out_path.write_text(json.dumps(out, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"SUMMARY realworld-os-v1 [{args.label}]: {passed}/{total} CI95={out['summary']['wilson_ci95']} -> {out_path}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
