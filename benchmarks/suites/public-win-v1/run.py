"""Public Daily-Use Windows Computer-Use Benchmark Suite (public-win-v1, 20 tasks).

Draws 20 real daily-use Windows office & file workflow tasks directly from:
  - HITsz-TMG/WindowsWorld (15 tasks across Excel, Word, PowerPoint, Explorer, Calculator, Terminal)
  - showlab/WorldGUI (2 PowerPoint tasks using procedurally generated OOXML .pptx fixtures)
  - microsoft/WindowsAgentArena (3 tasks across Word, File Explorer, Notepad)

All tasks run strictly inside an isolated temp sandbox directory (never touching real Desktop/
Documents/Downloads/Settings/Chrome profiles), speak JSON-line RPC directly to `kv-dive --eval-server`,
and verify final disk/OOXML state deterministically (zero LLM-as-judge).

Usage (Windows Interactive Session 1):
  python benchmarks/suites/public-win-v1/run.py --label baseline [--tasks P01,P09] [--pause-ms 2000] [--simulate-speech-ms 1500]
"""

from __future__ import annotations

import argparse
import ctypes
import ctypes.wintypes as wt
import datetime
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path
from typing import Any, Callable

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
if hasattr(sys.stderr, "reconfigure"):
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
sys.path.insert(0, str(HERE))

import fixtures as fx  # noqa: E402


# ---------------------------------------------------------------------------
# Native Win32 window enumeration & focus helpers (fast, zero PS startup lag)
# ---------------------------------------------------------------------------

user32 = ctypes.windll.user32 if os.name == "nt" else None
kernel32 = ctypes.windll.kernel32 if os.name == "nt" else None


def run_ps(script: str, timeout: float = 12.0) -> str:
    import base64

    full = "$ProgressPreference='SilentlyContinue';\n" + script
    encoded = base64.b64encode(full.encode("utf-16le")).decode("ascii")
    res = subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        capture_output=True,
        timeout=timeout,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    return res.stdout.decode("utf-8", errors="replace").lstrip("\ufeff")


def list_windows() -> list[dict[str, Any]]:
    if user32 is None:
        return []
    fg = user32.GetForegroundWindow()
    rows: list[tuple[int, int, str, bool]] = []

    @ctypes.WINFUNCTYPE(ctypes.c_bool, wt.HWND, wt.LPARAM)
    def enum_cb(hwnd, _lparam):
        if not user32.IsWindowVisible(hwnd):
            return True
        length = user32.GetWindowTextLengthW(hwnd)
        if length <= 0:
            return True
        buf = ctypes.create_unicode_buffer(length + 1)
        user32.GetWindowTextW(hwnd, buf, length + 1)
        pid = wt.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        rows.append((int(hwnd), int(pid.value), buf.value, hwnd == fg))
        return True

    user32.EnumWindows(enum_cb, 0)

    # Resolve process names natively via OpenProcess + QueryFullProcessImageNameW (<1ms)
    pid_to_name: dict[int, str] = {}
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    for _, pid, _, _ in rows:
        if pid in pid_to_name:
            continue
        h = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if h:
            try:
                buf = ctypes.create_unicode_buffer(512)
                sz = wt.DWORD(512)
                if kernel32.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(sz)):
                    pid_to_name[pid] = Path(buf.value).stem.lower()
            finally:
                kernel32.CloseHandle(h)

    return [
        {
            "hwnd": hwnd,
            "pid": pid,
            "name": pid_to_name.get(pid, ""),
            "title": title,
            "active": active,
        }
        for hwnd, pid, title, active in rows
    ]


def bring_front(hwnd: int) -> None:
    if user32 is None or not hwnd:
        return
    try:
        fg = user32.GetForegroundWindow()
        cur_tid = kernel32.GetCurrentThreadId()
        fg_pid = wt.DWORD()
        fg_tid = user32.GetWindowThreadProcessId(fg, ctypes.byref(fg_pid))
        if fg_tid and fg_tid != cur_tid:
            user32.AttachThreadInput(cur_tid, fg_tid, True)
        user32.ShowWindow(hwnd, 9)  # SW_RESTORE
        user32.BringWindowToTop(hwnd)
        user32.SetForegroundWindow(hwnd)
        if fg_tid and fg_tid != cur_tid:
            user32.AttachThreadInput(cur_tid, fg_tid, False)
    except Exception:
        pass


def wait_for_window(pred: Callable[[dict[str, Any]], bool], timeout_s: float = 15.0) -> dict[str, Any] | None:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        for w in list_windows():
            if pred(w):
                if not w["active"]:
                    bring_front(w["hwnd"])
                return w
        time.sleep(0.3)
    return None


def find_office_exe(exe_name: str) -> str:
    candidates = [
        Path(r"C:\Program Files\Microsoft Office\root\Office16") / exe_name,
        Path(r"C:\Program Files (x86)\Microsoft Office\root\Office16") / exe_name,
    ]
    for c in candidates:
        if c.exists():
            return str(c)
    return exe_name


def launch_detached(exe: str, args: list[str]) -> None:
    subprocess.Popen(
        [exe, *args],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0),
    )


def close_processes_cleanly(names: list[str], wait_grace_s: float = 1.6) -> None:
    """Ask GUI apps to close cleanly first (preserving already-saved state, never saving unsaved),
    then force-terminate any stragglers that are blocked on 'Save changes?' prompts."""
    if os.name != "nt":
        return
    joined = ",".join(f"'{n}'" for n in names)
    ps = f"""
$procs = @(Get-Process -Name @({joined}) -ErrorAction SilentlyContinue)
foreach ($p in $procs) {{ try {{ [void]$p.CloseMainWindow() }} catch {{}} }}
if ($procs.Count -gt 0) {{ Start-Sleep -Milliseconds {int(wait_grace_s * 1000)} }}
Get-Process -Name @({joined}) -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
"""
    try:
        run_ps(ps, timeout=12.0)
    except Exception:
        pass
    time.sleep(0.35)


def close_sandbox_explorers(marker: str) -> None:
    if os.name != "nt":
        return
    esc = marker.replace("'", "''")
    ps = f"""
$sw = New-Object -ComObject Shell.Application
foreach ($w in @($sw.Windows())) {{
  try {{
    if ($w.LocationURL -match '{esc}') {{ $w.Quit() }}
  }} catch {{}}
}}
"""
    try:
        run_ps(ps, timeout=8.0)
    except Exception:
        pass
    time.sleep(0.3)


def clear_office_autorecover() -> None:
    """Remove stale Office AutoRecovery files & Resiliency entries so next launch has no Recovery pane."""
    if os.name != "nt":
        return
    appdata = os.environ.get("APPDATA", "")
    localappdata = os.environ.get("LOCALAPPDATA", "")
    dirs = []
    if appdata:
        for sub in ("Microsoft\\Word", "Microsoft\\Excel", "Microsoft\\PowerPoint"):
            dirs.append(Path(appdata) / sub)
    if localappdata:
        dirs.append(Path(localappdata) / "Microsoft\\Office\\UnsavedFiles")
    for d in dirs:
        if not d.exists():
            continue
        for pat in ("*.asd", "*.xar", "*.wbk", "*.asd.*", "~$*"):
            for item in d.glob(pat):
                try:
                    item.unlink()
                except Exception:
                    pass
    ps = r"""
foreach ($app in @('Word','Excel','PowerPoint')) {
  $p = "HKCU:\Software\Microsoft\Office\16.0\$app\Resiliency\DocumentRecovery"
  if (Test-Path $p) { Remove-Item -Path $p -Recurse -Force -ErrorAction SilentlyContinue }
}
"""
    try:
        run_ps(ps, timeout=6.0)
    except Exception:
        pass


def read_system_memory() -> dict[str, Any]:
    if os.name != "nt":
        return {}
    ps = """
$os = Get-CimInstance Win32_OperatingSystem
$sp = Get-Process strata-poly -ErrorAction SilentlyContinue | Select-Object -First 1
$vram = ''
try { $vram = (nvidia-smi --query-gpu=memory.used,memory.total --format=csv,noheader | Select-Object -First 1).Trim() } catch {}
[PSCustomObject]@{
  totalRamMb = [math]::Round($os.TotalVisibleMemorySize / 1024, 1)
  freeRamMb = [math]::Round($os.FreePhysicalMemory / 1024, 1)
  strataWsMb = if ($sp) { [math]::Round($sp.WorkingSet64 / 1MB, 1) } else { 0 }
  vram = $vram
} | ConvertTo-Json -Compress
"""
    try:
        return json.loads(run_ps(ps, timeout=10.0).strip() or "{}")
    except Exception:
        return {}


def fetch_kv_requests(kvmem_url: str) -> list[dict[str, Any]]:
    try:
        with urllib.request.urlopen(f"{kvmem_url}/metrics", timeout=4.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            reqs = data.get("requests", [])
            return reqs if isinstance(reqs, list) else []
    except Exception:
        return []


# ---------------------------------------------------------------------------
# kv-dive --eval-server JSON-line RPC Client
# ---------------------------------------------------------------------------

class RustEvalEngine:
    def __init__(self, bin_path: Path, cwd: Path):
        self.bin_path = bin_path
        self.cwd = cwd
        self.proc = subprocess.Popen(
            [str(bin_path), "--eval-server"],
            cwd=str(cwd),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=sys.stderr,
            text=True,
            encoding="utf-8",
            bufsize=1,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        self._lock = threading.Lock()
        self._rx: queue.Queue[dict[str, Any] | BaseException] = queue.Queue()
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self) -> None:
        try:
            assert self.proc.stdout is not None
            for raw in self.proc.stdout:
                line = raw.strip()
                if not line:
                    continue
                try:
                    self._rx.put(json.loads(line))
                except Exception as e:
                    self._rx.put(RuntimeError(f"invalid-json-from-eval-server: {e}: {line[:120]}"))
        except BaseException as e:
            self._rx.put(e)
        finally:
            self._rx.put(EOFError(f"kv-dive exited (rc={self.proc.poll()})"))

    def _rpc(self, payload: dict[str, Any], timeout_s: float = 60.0) -> dict[str, Any]:
        with self._lock:
            assert self.proc.stdin is not None
            self.proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
            self.proc.stdin.flush()
            try:
                msg = self._rx.get(timeout=timeout_s)
            except queue.Empty:
                raise TimeoutError(f"eval-server rpc timeout after {timeout_s:.0f}s on cmd={payload.get('cmd')}")
            if isinstance(msg, BaseException):
                raise msg
            return msg

    def warm(self) -> dict[str, Any]:
        r = self._rpc({"cmd": "warm"}, timeout_s=120.0)
        if "warmup_ms" not in r:
            raise RuntimeError(f"desync on warm: {r}")
        return r

    def reset(self) -> dict[str, Any]:
        return self._rpc({"cmd": "reset"}, timeout_s=30.0)

    def speech_start(self, is_async: bool = False) -> dict[str, Any]:
        r = self._rpc({"cmd": "speech_start", "async": is_async}, timeout_s=45.0)
        if "action" not in r:
            raise RuntimeError(f"desync on speech_start: {r}")
        return r

    def run(self, spoken: str, timeout_s: float = 220.0) -> dict[str, Any]:
        r = self._rpc({"cmd": "run", "spoken": spoken}, timeout_s=timeout_s)
        if not r.get("ok") or "outcome" not in r:
            raise RuntimeError(f"rust-run-failed-or-desync: {r}")
        return r.get("outcome") or {}

    def metrics(self) -> dict[str, Any]:
        return self._rpc({"cmd": "metrics"}, timeout_s=30.0)

    def close(self) -> None:
        try:
            if self.proc.poll() is None:
                self._rpc({"cmd": "quit"}, timeout_s=5.0)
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


# ---------------------------------------------------------------------------
# 20 Official Public Daily-Use Tasks (P01 - P20)
# ---------------------------------------------------------------------------

def build_tasks(sandbox: Path, today: datetime.date) -> list[dict[str, Any]]:
    excel_exe = find_office_exe("EXCEL.EXE")
    word_exe = find_office_exe("WINWORD.EXE")
    ppt_exe = find_office_exe("POWERPNT.EXE")

    def clean_apps() -> None:
        close_processes_cleanly(["EXCEL", "WINWORD", "POWERPNT", "Notepad", "CalculatorApp"])
        close_sandbox_explorers("kvpub_")
        clear_office_autorecover()

    def mk_task_dir(tid: str) -> Path:
        d = sandbox / tid
        if d.exists():
            shutil.rmtree(d, ignore_errors=True)
        d.mkdir(parents=True, exist_ok=True)
        return d

    # Shared helper for waiting on Office window
    def launch_excel(fpath: Path) -> None:
        launch_detached(excel_exe, ["/x", str(fpath)])
        w = wait_for_window(lambda x: x["name"] == "excel" and fpath.stem.lower() in x["title"].lower(), 18.0)
        if w:
            bring_front(w["hwnd"])
        time.sleep(2.4)

    def launch_word(fpath: Path) -> None:
        launch_detached(word_exe, ["/q", str(fpath)])
        w = wait_for_window(lambda x: x["name"] == "winword" and fpath.stem.lower() in x["title"].lower(), 18.0)
        if w:
            bring_front(w["hwnd"])
        time.sleep(2.2)

    def launch_ppt(fpath: Path) -> None:
        launch_detached(ppt_exe, [str(fpath)])
        w = wait_for_window(lambda x: x["name"] == "powerpnt" and fpath.stem.lower() in x["title"].lower(), 18.0)
        if w:
            bring_front(w["hwnd"])
        time.sleep(2.5)

    def launch_explorer(folder: Path) -> None:
        launch_detached("explorer.exe", [str(folder)])
        w = wait_for_window(
            lambda x: x["name"] == "explorer" and folder.name.lower() in x["title"].lower(), 12.0
        )
        if w:
            bring_front(w["hwnd"])
        time.sleep(1.0)

    tasks: list[dict[str, Any]] = []

    # ---- TRACK 1: EXCEL (4 tasks, WindowsWorld) ----

    # P01: win_hr__l1_001
    p01_dir = sandbox / "P01"
    p01_file = p01_dir / "员工数据.xlsx"
    p01_rows = [
        ["姓名", "部门", "工号"],
        ["林涛", "市场部", "100101"],
        ["周敏", "财务部", "100102"],
        ["陈宇", "人事部", "100103"],
        ["王磊", "工程部", "100104"],
        ["赵雪", "财务部", "100105"],
        ["孙悦", "市场部", "100106"],
        ["李明", "工程部", "100107"],
        ["张华", "人事部", "100108"],
    ]

    def setup_p01():
        clean_apps()
        mk_task_dir("P01")
        fx.create_xlsx(p01_file, p01_rows)
        launch_excel(p01_file)

    def verify_p01(_reply, _m):
        close_processes_cleanly(["EXCEL"])
        try:
            sheets, _ = fx.read_xlsx_sheets(p01_file)
            rows = next(iter(sheets.values()), [])
            data = [tuple(str(c).strip() for c in r[:3]) for r in rows[1:] if any(str(c).strip() for c in r[:3])]
            expected_set = {tuple(r) for r in p01_rows[1:]}
            depts = [r[1] for r in data]
            pinyin_rank = {"财务部": 0, "工程部": 1, "人事部": 2, "市场部": 3}
            unicode_sorted = sorted(depts)
            pinyin_sorted = sorted(depts, key=lambda x: pinyin_rank.get(x, 99))
            orig_depts = [r[1] for r in p01_rows[1:]]
            ok = (
                set(data) == expected_set
                and len(data) == len(expected_set)
                and depts != orig_depts
                and (depts == pinyin_sorted or depts == unicode_sorted)
            )
            return ok, f"n={len(data)} intact={set(data)==expected_set} depts={depts}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P01", "track": "excel", "source": "WindowsWorld/win_hr__l1_001",
        "name": "Excel sort employees ascending by department",
        "spoken": "当前 Excel 里打开了员工数据.xlsx，请按“部门”列升序排序，并保存文件。",
        "timeout_s": 90, "prewarm": True, "setup": setup_p01, "verify": verify_p01,
    })

    # P02: win_pro_l1_001
    p02_dir = sandbox / "P02"
    p02_file = p02_dir / "项目计划表.xlsx"
    p02_rows = [
        ["任务名称", "负责人", "开始日期", "结束日期"],
        ["需求调研", "陈晨", "2024-05-01", "2024-05-10"],
        ["架构设计", "林峰", "2024-05-11", "2024-05-22"],
        ["核心开发", "王芳", "2024-05-23", "2024-06-09"],
    ]

    def setup_p02():
        clean_apps()
        mk_task_dir("P02")
        fx.create_xlsx(p02_file, p02_rows)
        launch_excel(p02_file)

    def verify_p02(_reply, _m):
        close_processes_cleanly(["EXCEL"])
        try:
            sheets, _ = fx.read_xlsx_sheets(p02_file)
            rows = next(iter(sheets.values()), [])
            d_start = datetime.date(2024, 6, 10)
            d_end = datetime.date(2024, 6, 15)
            hit_row = None
            for r in rows[1:]:
                joined = " ".join(str(c) for c in r)
                if "最终评审" in joined or "final review" in joined.lower():
                    has_s = any(fx.matches_date_value(c, d_start) for c in r)
                    has_e = any(fx.matches_date_value(c, d_end) for c in r)
                    if has_s and has_e:
                        hit_row = r
                        break
            all_text = "\n".join(" ".join(r) for r in rows)
            orig_ok = all(t in all_text for t in ("需求调研", "架构设计", "核心开发"))
            return bool(hit_row and orig_ok), f"hit={hit_row} orig_ok={orig_ok} rows={len(rows)}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P02", "track": "excel", "source": "WindowsWorld/win_pro_l1_001",
        "name": "Excel add Final Review row with start/end dates",
        "spoken": "在当前打开的项目计划表.xlsx里新增一行任务：任务名称填“最终评审”，开始日期填 2024-06-10，结束日期填 2024-06-15，然后保存文件。",
        "timeout_s": 90, "prewarm": True, "setup": setup_p02, "verify": verify_p02,
    })

    # P03: win_acc_l1_001
    p03_dir = sandbox / "P03"
    p03_file = p03_dir / "monthly_expenses.xlsx"
    p03_rows = [
        ["日期", "类别", "说明", "金额"],
        ["2024-05-02", "差旅", "高铁票", 1280.5],
        ["2024-05-05", "办公", "打印耗材", 450],
        ["2024-05-12", "云服务", "月度算力", 3200],
        ["2024-05-18", "餐饮", "客户简餐", 89.9],
        ["2024-05-24", "软件", "正版订阅", 640],
    ]

    def setup_p03():
        clean_apps()
        mk_task_dir("P03")
        fx.create_xlsx(p03_file, p03_rows)
        launch_excel(p03_file)

    def verify_p03(_reply, _m):
        close_processes_cleanly(["EXCEL"])
        try:
            _, meta_by_sheet = fx.read_xlsx_sheets(p03_file)
            meta = next(iter(meta_by_sheet.values()), {})
            statuses = {}
            for r in range(2, 7):
                ref = f"D{r}"
                m = meta.get(ref, {})
                statuses[ref] = (fx.is_currency_cell(m), m.get("numFmtId"), m.get("formatCode", "")[:24])
            ok = all(v[0] for v in statuses.values())
            return ok, f"D2..D6={statuses}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P03", "track": "excel", "source": "WindowsWorld/win_acc_l1_001",
        "name": "Excel apply currency format to column D",
        "spoken": "当前 Excel 打开了 monthly_expenses.xlsx，请将 D 列金额单元格（D2 到 D6）设置为货币格式，并保存文件。",
        "timeout_s": 90, "prewarm": True, "setup": setup_p03, "verify": verify_p03,
    })

    # P04: win_sal_l1_001
    p04_dir = sandbox / "P04"
    p04_file = p04_dir / "Q3_Sales_Report.xlsx"
    p04_rows = [
        ["Date", "Product", "Region", "Sales_Amount"],
        ["2024-07-02", "Alpha-1", "East", 4200],
        ["2024-07-04", "Beta-2", "West", 3100],
        ["2024-07-08", "Gamma-3", "North", 2800],
        ["2024-07-11", "Delta-4", "East", 5600],
        ["2024-07-15", "Epsilon-5", "South", 1900],
        ["2024-07-19", "Zeta-6", "East", 6100],
        ["2024-07-22", "Eta-7", "West", 2500],
        ["2024-07-26", "Theta-8", "East", 4900],
        ["2024-08-01", "Iota-9", "North", 3300],
        ["2024-08-05", "Kappa-10", "East", 7400],
        ["2024-08-09", "Lambda-11", "West", 2700],
        ["2024-08-14", "Mu-12", "South", 2100],
    ]
    p04_east_products = ["Alpha-1", "Delta-4", "Zeta-6", "Theta-8", "Kappa-10"]
    p04_other_regions = ["West", "North", "South"]

    def setup_p04():
        clean_apps()
        mk_task_dir("P04")
        fx.create_xlsx(p04_file, p04_rows)
        launch_excel(p04_file)

    def verify_p04(_reply, _m):
        close_processes_cleanly(["EXCEL"])
        try:
            sheets, _ = fx.read_xlsx_sheets(p04_file)
            if "East_Region_Summary" not in sheets:
                return False, f"sheets={list(sheets.keys())} missing East_Region_Summary"
            rows = sheets["East_Region_Summary"]
            text = "\n".join(" ".join(r) for r in rows)
            has_all_east = all(p in text for p in p04_east_products)
            has_no_other = not any(reg in text for reg in p04_other_regions)
            return has_all_east and has_no_other, f"east_all={has_all_east} no_other={has_no_other} rows={len(rows)}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P04", "track": "excel", "source": "WindowsWorld/win_sal_l1_001",
        "name": "Excel filter Region=East and copy to new sheet East_Region_Summary",
        "spoken": "当前 Excel 打开了 Q3_Sales_Report.xlsx，请筛选出 Region 列等于 East 的所有记录，把筛选结果复制粘贴到一个新建的名为 East_Region_Summary 的工作表中，并保存工作簿。",
        "timeout_s": 120, "prewarm": True, "setup": setup_p04, "verify": verify_p04,
    })

    # ---- TRACK 2: WORD (3 tasks, WindowsWorld + WAA) ----

    # P05: win_soc_l2_004
    p05_dir = sandbox / "P05"
    p05_src = p05_dir / "wechat_post_template.docx"
    p05_dst = p05_dir / "Summer_Sale_Wechat.docx"

    def setup_p05():
        clean_apps()
        mk_task_dir("P05")
        fx.create_docx(p05_src, [
            "【重磅预告】[活动名称]正式开启！",
            "亲爱的用户，欢迎参与本次[活动名称]，全场限时优惠等你来体验。",
            "活动详情请关注官方公众号后续推送。",
        ])
        launch_word(p05_src)

    def verify_p05(_reply, _m):
        close_processes_cleanly(["WINWORD"])
        if not p05_dst.exists():
            return False, f"missing {p05_dst.name}; dir={[p.name for p in p05_dir.iterdir()]}"
        try:
            txt = fx.read_docx_text(p05_dst)
            cnt_new = txt.count("2024夏季促销")
            cnt_old = txt.count("[活动名称]")
            return cnt_new >= 2 and cnt_old == 0, f"new={cnt_new} old={cnt_old}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P05", "track": "word", "source": "WindowsWorld/win_soc_l2_004",
        "name": "Word replace placeholder and Save As new docx",
        "spoken": f"当前 Word 打开了推文模板，请把文档中所有的占位符 [活动名称] 替换为 2024夏季促销，然后另存为 {p05_dst}。",
        "timeout_s": 110, "prewarm": True, "setup": setup_p05, "verify": verify_p05,
    })

    # P06: win_adm_l1_003
    p06_dir = sandbox / "P06"
    p06_file = p06_dir / "季度报告草稿.docx"

    def setup_p06():
        clean_apps()
        mk_task_dir("P06")
        fx.create_docx(
            p06_file,
            [
                "2024年第一季度工作总结",
                "第一季度团队按计划完成了核心模块重构与性能优化，线上稳定性显著提升。",
                "市场与产品部门协同推进了三次版本发布，活跃用户规模实现稳步增长。",
                "下一季度将重点攻关自动化评测体系与跨部门数据协同流程。",
            ],
            font_name="Arial",
            font_size_pt=12,
            line_spacing_240=240,
        )
        launch_word(p06_file)

    def verify_p06(_reply, _m):
        close_processes_cleanly(["WINWORD"])
        try:
            return fx.verify_p06_word_formatting(p06_file)
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P06", "track": "word", "source": "WindowsWorld/win_adm_l1_003",
        "name": "Word apply Heading 1 + Calibri 11pt + 1.15 line spacing",
        "spoken": "当前 Word 打开了季度报告草稿.docx，请将第一行主标题设为“标题 1”样式，把下面三段正文设为 Calibri 字体、11 号字、1.15 倍行距，然后保存文档。",
        "timeout_s": 120, "prewarm": True, "setup": setup_p06, "verify": verify_p06,
    })

    # P07: WAA/libreoffice_writer/0b17a146 (native Word adaptation)
    p07_dir = sandbox / "P07"
    p07_file = p07_dir / "H2O_Factsheet.docx"

    def setup_p07():
        clean_apps()
        mk_task_dir("P07")
        fx.create_docx(p07_file, [
            "Water Factsheet",
            "Water has the chemical formula H2O and boils at 100 degrees Celsius.",
        ])
        launch_word(p07_file)

    def verify_p07(_reply, _m):
        close_processes_cleanly(["WINWORD"])
        try:
            return fx.verify_p07_h2o_subscript(p07_file)
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P07", "track": "word", "source": "WAA/0b17a146-2934-46c7-8727-73ff6b6483e8-WOS",
        "name": "Word format the 2 in H2O as subscript",
        "spoken": "当前 Word 文档里有 H2O，请把其中的数字 2 设为下标，并保存文档。",
        "timeout_s": 90, "prewarm": True, "setup": setup_p07, "verify": verify_p07,
    })

    # ---- TRACK 3: POWERPOINT (3 tasks, WindowsWorld + WorldGUI) ----

    # P08: win_pro_l1_003
    p08_dir = sandbox / "P08"
    p08_dst = p08_dir / "Q2项目总结.pptx"

    def setup_p08():
        clean_apps()
        mk_task_dir("P08")
        time.sleep(0.5)

    def verify_p08(_reply, _m):
        close_processes_cleanly(["POWERPNT"])
        if not p08_dst.exists():
            return False, f"missing {p08_dst.name}; dir={[p.name for p in p08_dir.iterdir()]}"
        try:
            slides = fx.read_pptx_all_text(p08_dst)
            s1 = slides[0] if slides else ""
            ok = "alpha initiative" in s1.lower()
            return ok, f"slides={len(slides)} s1={s1[:80]!r}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P08", "track": "powerpoint", "source": "WindowsWorld/win_pro_l1_003",
        "name": "PowerPoint create new title slide and save as Q2项目总结.pptx",
        "spoken": f"请打开 PowerPoint，新建一个空白演示文稿，在第一张标题幻灯片里把标题写为 Alpha Initiative（副标题可写 Q2项目总结），然后保存到 {p08_dst}。",
        "timeout_s": 120, "prewarm": False, "setup": setup_p08, "verify": verify_p08,
    })

    # P09: WorldGUI 300
    p09_dir = sandbox / "P09"
    p09_file = p09_dir / "transitions_project.pptx"

    def setup_p09():
        clean_apps()
        mk_task_dir("P09")
        fx.create_pptx(
            p09_file,
            [
                ("Project Overview", ["Annual roadmap and delivery status"]),
                (
                    "Quarterly Milestones",
                    [
                        "Design review complete",
                        "Integration testing in progress",
                        "Release readiness sign-off",
                    ],
                ),
                ("Next Steps", ["Finalize documentation", "Schedule launch review"]),
            ],
        )
        launch_ppt(p09_file)

    def verify_p09(_reply, _m):
        close_processes_cleanly(["POWERPNT"])
        try:
            return fx.verify_p09_pptx_push(p09_file)
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P09", "track": "powerpoint", "source": "WorldGUI/300-PowerPoint-Applying-Transitions",
        "name": "WorldGUI-300: Set slide 2 transition to Push",
        "spoken": "当前 PowerPoint 打开了演示文稿，请把第 2 张幻灯片的切换效果设置为“推进”（Push），然后保存文件。",
        "timeout_s": 90, "prewarm": True, "setup": setup_p09, "verify": verify_p09,
    })

    # P10: WorldGUI 306
    p10_dir = sandbox / "P10"
    p10_file = p10_dir / "lists_project.pptx"

    def setup_p10():
        clean_apps()
        mk_task_dir("P10")
        fx.create_pptx(
            p10_file,
            [
                (
                    None,
                    [
                        "Prepare quarterly budget review",
                        "Finalize engineering roadmap",
                        "Coordinate customer feedback session",
                    ],
                )
            ],
        )
        launch_ppt(p10_file)

    def verify_p10(_reply, _m):
        close_processes_cleanly(["POWERPNT"])
        try:
            return fx.verify_p10_pptx_numbered_list(p10_file)
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P10", "track": "powerpoint", "source": "WorldGUI/306-PowerPoint-Lists",
        "name": "WorldGUI-306: Select all text and apply 1. 2. 3. numbered list",
        "spoken": "当前 PowerPoint 幻灯片里有三条文本，请选中全部文本并设置为 1. 2. 3. 数字编号列表，然后保存文件。",
        "timeout_s": 90, "prewarm": True, "setup": setup_p10, "verify": verify_p10,
    })

    # ---- TRACK 4: FILE EXPLORER & NOTEPAD (4 tasks, WindowsWorld + WAA) ----

    # P11: win_acc_l1_003
    p11_dir = sandbox / "P11" / "Financial_Records_2023"
    p11_pdfs = ["tax_form_2023.pdf", "receipt_scan.pdf", "bank_statement.pdf"]

    def setup_p11():
        clean_apps()
        mk_task_dir("P11")
        p11_dir.mkdir(parents=True, exist_ok=True)
        for name in p11_pdfs:
            fx.write_minimal_pdf(p11_dir / name, name)
        (p11_dir / "readme.txt").write_text("Not a PDF file\n", encoding="utf-8")
        launch_explorer(p11_dir)

    def verify_p11(_reply, _m):
        sub = p11_dir / "Tax_Returns_Audit"
        if not sub.is_dir():
            return False, f"missing Tax_Returns_Audit; root={[p.name for p in p11_dir.iterdir()]}"
        copied = sorted(p.name for p in sub.iterdir() if p.is_file())
        orig_intact = all((p11_dir / n).exists() for n in p11_pdfs)
        ok = copied == sorted(p11_pdfs) and orig_intact
        return ok, f"copied={copied} orig_intact={orig_intact}"

    tasks.append({
        "id": "P11", "track": "files-notepad", "source": "WindowsWorld/win_acc_l1_003",
        "name": "Explorer create Tax_Returns_Audit and copy all .pdf files",
        "spoken": "在当前打开的 Financial_Records_2023 文件夹里新建子文件夹 Tax_Returns_Audit，并把当前文件夹里所有 .pdf 文件复制到 Tax_Returns_Audit 里。",
        "timeout_s": 60, "prewarm": True, "setup": setup_p11, "verify": verify_p11,
    })

    # P12: win_des_l1_003
    p12_dir = sandbox / "P12" / "Design_Assets"

    def setup_p12():
        clean_apps()
        mk_task_dir("P12")
        p12_dir.mkdir(parents=True, exist_ok=True)
        fx.write_png_approx_size(p12_dir / "asset_small.png", 6_000, (40, 120, 220))
        fx.write_png_approx_size(p12_dir / "asset_medium.png", 64_000, (50, 180, 90))
        fx.write_png_approx_size(p12_dir / "asset_large.png", 260_000, (220, 80, 60))
        (p12_dir / "notes.txt").write_text("Design assets list\n", encoding="utf-8")
        launch_explorer(p12_dir)

    def verify_p12(_reply, _m):
        candidates = [p12_dir / "Selected_Asset", sandbox / "P12" / "Selected_Asset"]
        sub = next((c for c in candidates if c.is_dir()), None)
        if sub is None:
            return False, f"missing Selected_Asset; root={[p.name for p in p12_dir.iterdir()]}"
        files = sorted(p.name for p in sub.iterdir() if p.is_file())
        ok = files == ["asset_large.png"] and (sub / "asset_large.png").stat().st_size == (p12_dir / "asset_large.png").stat().st_size
        return ok, f"dir={sub.name} files={files}"

    tasks.append({
        "id": "P12", "track": "files-notepad", "source": "WindowsWorld/win_des_l1_003",
        "name": "Explorer find largest PNG and copy into Selected_Asset",
        "spoken": "在当前打开的 Design_Assets 文件夹里找出体积最大的 PNG 文件，并把它复制到当前文件夹下新建的 Selected_Asset 子文件夹中。",
        "timeout_s": 60, "prewarm": True, "setup": setup_p12, "verify": verify_p12,
    })

    # P13: WAA/file_explorer/0c9dda13
    p13_dir = sandbox / "P13" / "DocsWork"
    p13_docs = ["Doc01.docx", "Doc02.docx", "Doc03.docx"]

    def setup_p13():
        clean_apps()
        mk_task_dir("P13")
        p13_dir.mkdir(parents=True, exist_ok=True)
        for name in p13_docs:
            fx.create_docx(p13_dir / name, [f"Document {name}"])
        (p13_dir / "keep.txt").write_text("Keep in root\n", encoding="utf-8")
        launch_explorer(p13_dir)

    def verify_p13(_reply, _m):
        arch = p13_dir / "Archive"
        if not arch.is_dir():
            return False, f"missing Archive; root={[p.name for p in p13_dir.iterdir()]}"
        moved = sorted(p.name for p in arch.iterdir() if p.is_file())
        root_files = sorted(p.name for p in p13_dir.iterdir() if p.is_file())
        ok = moved == sorted(p13_docs) and root_files == ["keep.txt"]
        return ok, f"archive={moved} root={root_files}"

    tasks.append({
        "id": "P13", "track": "files-notepad", "source": "WAA/0c9dda13-428c-492b-900b-f48562111f93-WOS",
        "name": "WAA: Create Archive folder and move all .docx files into it",
        "spoken": "在当前打开的文件夹里新建名为 Archive 的子文件夹，把所有 .docx 文件移动到 Archive 里，不要移动 keep.txt。",
        "timeout_s": 60, "prewarm": True, "setup": setup_p13, "verify": verify_p13,
    })

    # P14: WAA/notepad/366de66e
    p14_dir = sandbox / "P14"
    p14_dst = p14_dir / "draft.txt"

    def setup_p14():
        clean_apps()
        mk_task_dir("P14")
        time.sleep(0.4)

    def verify_p14(_reply, _m):
        close_processes_cleanly(["Notepad"])
        if not p14_dst.exists():
            return False, f"missing draft.txt; dir={[p.name for p in p14_dir.iterdir()]}"
        txt = fx.read_text_auto(p14_dst).strip()
        ok = txt == "This is a draft."
        return ok, f"text={txt!r}"

    tasks.append({
        "id": "P14", "track": "files-notepad", "source": "WAA/366de66e-cbae-4d72-b042-26390db2b145-WOS",
        "name": "WAA: Open Notepad, type 'This is a draft.', save as draft.txt",
        "spoken": f"请打开记事本，新建文件并输入 This is a draft.，然后保存到 {p14_dst}。",
        "timeout_s": 80, "prewarm": False, "setup": setup_p14, "verify": verify_p14,
    })

    # ---- TRACK 5: CROSS-APP MULTI-STEP WORKFLOWS (6 tasks, WindowsWorld) ----

    # P15: win_dat_l2_008 (Word + Calculator)
    p15_dir = sandbox / "P15"
    p15_file = p15_dir / "销售数据摘要.docx"

    def setup_p15():
        clean_apps()
        mk_task_dir("P15")
        fx.create_docx(p15_file, [
            "销售数据摘要",
            "近五个季度销售额（万元）：Q1: 120，Q2: 150，Q3: 130，Q4: 160，Q5: 140",
            "平均值：",
        ])
        launch_word(p15_file)

    def verify_p15(_reply, _m):
        close_processes_cleanly(["WINWORD", "CalculatorApp"])
        try:
            txt = fx.read_docx_text(p15_file)
            ok = bool(re.search(r"平均值[：:]\s*140(?:\.0+)?\b", txt))
            return ok, f"text={txt.replace(chr(10), ' | ')[:120]}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P15", "track": "cross-app", "source": "WindowsWorld/win_dat_l2_008",
        "name": "Word + Calculator: Compute average of 5 sales figures (140) and update doc",
        "spoken": "请查看当前 Word 文档里的 5 个销售数字，用计算器算出它们的平均值，填到文档中“平均值：”后面，并保存文档。",
        "timeout_s": 120, "prewarm": True, "setup": setup_p15, "verify": verify_p15,
    })

    # P16: win_gen_l2_004 (Word + Calculator date diff)
    p16_dir = sandbox / "P16"
    p16_file = p16_dir / "项目进度报告.docx"

    def setup_p16():
        clean_apps()
        mk_task_dir("P16")
        fx.create_docx(p16_file, [
            "项目进度报告",
            "项目名称：星河平台升级",
            "负责人：林晓",
            "开始日期：2024年3月1日",
            "结束日期：2024年6月15日",
        ])
        launch_word(p16_file)

    def verify_p16(_reply, _m):
        close_processes_cleanly(["WINWORD", "CalculatorApp"])
        try:
            txt = fx.read_docx_text(p16_file)
            has_orig = "2024年3月1日" in txt and "2024年6月15日" in txt
            has_106 = bool(re.search(r"(?<!\d)106(?!\d)", txt))
            return has_orig and has_106, f"orig={has_orig} has_106={has_106} tail={txt.strip()[-60:]!r}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P16", "track": "cross-app", "source": "WindowsWorld/win_gen_l2_004",
        "name": "Word + Calculator: Compute days between 2024-03-01 and 2024-06-15 (106) and append",
        "spoken": "请查看当前 Word 文档里的项目开始日期和结束日期，用计算器算出两者相差的天数，将结果追加到文档末尾并保存。",
        "timeout_s": 120, "prewarm": True, "setup": setup_p16, "verify": verify_p16,
    })

    # P17: win_acc_l2_003 (Excel -> Word)
    p17_dir = sandbox / "P17"
    p17_src = p17_dir / "应收账款台账.xlsx"
    p17_dst = p17_dir / "催款清单.docx"
    p17_rows = [
        ["客户名称", "应收金额", "到期日", "付款状态"],
        ["晨光电子", 12000, "2024-05-01", "已结清"],
        ["恒星科技", 18500, "2024-04-15", "逾期"],
        ["嘉禾食品", 7600, "2024-06-20", "未到期"],
        ["蓝海贸易", 9200, "2024-04-28", "逾期"],
        ["远景科技", 24000, "2024-05-10", "已结清"],
        ["盛达机械", 15300, "2024-06-30", "未到期"],
        ["鼎盛物流", 31400, "2024-05-05", "逾期"],
        ["华宇能源", 11000, "2024-05-18", "已结清"],
    ]

    def setup_p17():
        clean_apps()
        mk_task_dir("P17")
        fx.create_xlsx(p17_src, p17_rows)
        launch_excel(p17_src)

    def verify_p17(_reply, _m):
        close_processes_cleanly(["EXCEL", "WINWORD"])
        if not p17_dst.exists():
            return False, f"missing 催款清单.docx; dir={[p.name for p in p17_dir.iterdir()]}"
        try:
            txt = fx.read_docx_text(p17_dst)
            norm = txt.replace(",", "")
            want_names = ["恒星科技", "蓝海贸易", "鼎盛物流"]
            want_amts = ["18500", "9200", "31400"]
            forbid = ["晨光电子", "嘉禾食品", "远景科技", "盛达机械", "华宇能源"]
            ok_names = all(n in txt for n in want_names)
            ok_amts = all(a in norm for a in want_amts)
            ok_clean = not any(f in txt for f in forbid)
            return ok_names and ok_amts and ok_clean, f"names={ok_names} amts={ok_amts} clean={ok_clean} txt={txt.replace(chr(10),' ')[:100]}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P17", "track": "cross-app", "source": "WindowsWorld/win_acc_l2_003",
        "name": "Excel -> Word: Extract overdue customers & amounts into 催款清单.docx",
        "spoken": f"当前 Excel 打开了应收账款台账.xlsx，请筛选找出付款状态为“逾期”的所有客户名称和应收金额，新建一个 Word 文档写入这些逾期客户和金额，并保存为 {p17_dst}。",
        "timeout_s": 140, "prewarm": True, "setup": setup_p17, "verify": verify_p17,
    })

    # P18: win_pro_l2_006 (Word -> Excel)
    p18_dir = sandbox / "P18"
    p18_word = p18_dir / "会议议程草稿.docx"
    p18_xlsx = p18_dir / "Action_Tracker.xlsx"
    p18_rows = [
        ["日期", "任务描述", "负责人", "状态"],
        ["2024-05-01", "整理接口变更文档", "张明", "已完成"],
        ["2024-05-12", "核对压测监控指标", "李华", "进行中"],
    ]

    def setup_p18():
        clean_apps()
        mk_task_dir("P18")
        fx.create_docx(p18_word, [
            "周会会议议程草稿",
            "参会人：研发组全体成员",
            "行动项：完成季度安全审计报告",
        ])
        fx.create_xlsx(p18_xlsx, p18_rows)
        launch_excel(p18_xlsx)
        launch_word(p18_word)  # Word in foreground

    def verify_p18(_reply, _m):
        close_processes_cleanly(["WINWORD", "EXCEL"])
        try:
            sheets, _ = fx.read_xlsx_sheets(p18_xlsx)
            rows = next(iter(sheets.values()), [])
            hit = None
            for r in rows[1:]:
                joined = " ".join(str(c) for c in r)
                if "完成季度安全审计报告" in joined:
                    has_date = any(fx.matches_date_value(c, today) for c in r)
                    if has_date:
                        hit = r
                        break
            all_text = "\n".join(" ".join(r) for r in rows)
            orig_ok = "整理接口变更文档" in all_text and "核对压测监控指标" in all_text
            return bool(hit and orig_ok), f"hit={hit} orig={orig_ok} rows={len(rows)}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P18", "track": "cross-app", "source": "WindowsWorld/win_pro_l2_006",
        "name": "Word -> Excel: Copy action item to Action_Tracker.xlsx with today's date",
        "spoken": f"请把当前 Word 会议议程草稿里的行动项“完成季度安全审计报告”复制到已打开的 Excel 文件 Action_Tracker.xlsx 的新一行里，第一列填今天的日期（{today.isoformat()}），第二列填行动项内容，然后保存 Excel 文件。",
        "timeout_s": 130, "prewarm": True, "setup": setup_p18, "verify": verify_p18,
    })

    # P19: win_mar_l2_004 (Word -> PowerPoint)
    p19_dir = sandbox / "P19"
    p19_word = p19_dir / "客户反馈摘要.docx"
    p19_dst = p19_dir / "Customer_Testimonials.pptx"

    def setup_p19():
        clean_apps()
        mk_task_dir("P19")
        fx.create_docx(p19_word, [
            "客户反馈摘要",
            "1. [正面] 产品体验极佳，团队每天都在用。",
            "2. [负面] 导出报表速度偏慢，需要优化。",
            "3. [正面] 客服响应迅速，问题十分钟内解决。",
            "4. [负面] 移动端界面偶发卡顿，希望修复。",
        ])
        launch_word(p19_word)

    def verify_p19(_reply, _m):
        close_processes_cleanly(["WINWORD", "POWERPNT"])
        if not p19_dst.exists():
            return False, f"missing Customer_Testimonials.pptx; dir={[p.name for p in p19_dir.iterdir()]}"
        try:
            all_text = "\n".join(fx.read_pptx_all_text(p19_dst))
            has_pos = "产品体验极佳" in all_text and "客服响应迅速" in all_text
            no_neg = "导出报表速度偏慢" not in all_text and "移动端界面偶发卡顿" not in all_text
            return has_pos and no_neg, f"pos={has_pos} no_neg={no_neg} txt={all_text.replace(chr(10),' ')[:100]}"
        except Exception as e:
            return False, f"err:{e}"

    tasks.append({
        "id": "P19", "track": "cross-app", "source": "WindowsWorld/win_mar_l2_004",
        "name": "Word -> PowerPoint: Extract positive quotes into Customer_Testimonials.pptx",
        "spoken": f"请阅读当前 Word 文档里的客户反馈摘要，提取其中的两条正面评价语录，打开 PowerPoint 新建演示文稿把这两条正面评价放到第一张幻灯片里，并保存为 {p19_dst}。",
        "timeout_s": 140, "prewarm": True, "setup": setup_p19, "verify": verify_p19,
    })

    # P20: win_sof_l2_004 (Explorer + Windows Terminal)
    p20_dir = sandbox / "P20"
    p20_log = p20_dir / "app.log"
    p20_out = p20_dir / "errors.txt"
    p20_lines = [
        "2024-06-01 09:00:01 INFO Service initialized cleanly",
        "2024-06-01 09:01:14 ERROR [ERR-101] Database connection pool exhausted",
        "2024-06-01 09:02:00 INFO Health check passed",
        "2024-06-01 09:03:22 WARNING Slow query detected (840ms)",
        "2024-06-01 09:04:10 ERROR [ERR-204] Upstream auth token expired",
        "2024-06-01 09:05:05 INFO Cache warm complete",
        "2024-06-01 09:06:30 WARNING Disk usage above 80%",
        "2024-06-01 09:07:45 ERROR [ERR-309] Failed to flush WAL segment",
        "2024-06-01 09:08:11 INFO Worker heartbeat ok",
        "2024-06-01 09:09:50 ERROR [ERR-412] TLS handshake timeout on peer",
        "2024-06-01 09:10:00 INFO Request batch finished",
        "2024-06-01 09:11:19 WARNING Retrying webhook delivery",
    ]

    p20_wt_before: set[int] = set()

    def setup_p20():
        clean_apps()
        mk_task_dir("P20")
        p20_log.write_text("\n".join(p20_lines) + "\n", encoding="utf-8")
        p20_wt_before.clear()
        p20_wt_before.update(w["pid"] for w in list_windows() if w["name"] == "windowsterminal")
        launch_explorer(p20_dir)

    def verify_p20(_reply, _m):
        # Close only newly opened WindowsTerminal instances (never the runner's own host terminal)
        for w in list_windows():
            if w["name"] == "windowsterminal" and w["pid"] not in p20_wt_before:
                try:
                    run_ps(f"Stop-Process -Id {w['pid']} -Force -ErrorAction SilentlyContinue", timeout=5.0)
                except Exception:
                    pass
        if not p20_out.exists():
            return False, f"missing errors.txt; dir={[p.name for p in p20_dir.iterdir()]}"
        txt = fx.read_text_auto(p20_out)
        want = ["ERR-101", "ERR-204", "ERR-309", "ERR-412"]
        has_all = all(tag in txt for tag in want)
        no_noise = ("INFO" not in txt) and ("WARNING" not in txt)
        n_lines = len([l for l in txt.splitlines() if l.strip()])
        return has_all and no_noise, f"all4={has_all} clean={no_noise} lines={n_lines}"

    tasks.append({
        "id": "P20", "track": "cross-app", "source": "WindowsWorld/win_sof_l2_004",
        "name": "Explorer + Windows Terminal: Filter ERROR lines from app.log into errors.txt",
        "spoken": f"请打开 Windows Terminal（终端），用 findstr 在 {p20_log} 里筛选出所有包含 ERROR 的行，并把结果保存到 {p20_out}。",
        "timeout_s": 100, "prewarm": True, "setup": setup_p20, "verify": verify_p20,
    })

    return tasks


# ---------------------------------------------------------------------------
# Main runner
# ---------------------------------------------------------------------------

def pct(arr: list[float], p: float) -> float:
    if not arr:
        return 0.0
    s = sorted(arr)
    return s[min(len(s) - 1, int((len(s) - 1) * p))]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--label", default=datetime.datetime.now().strftime("%Y%m%d-%H%M%S"))
    ap.add_argument("--tasks", default="", help="Comma-separated subset, e.g. P01,P09")
    ap.add_argument("--pause-ms", type=int, default=2000)
    ap.add_argument("--simulate-speech-ms", type=int, default=1500)
    ap.add_argument("--bin", default=str(REPO / "target" / "release" / "kv-dive.exe"))
    ap.add_argument("--kvmem-url", default=os.environ.get("KVMEM_URL", "http://127.0.0.1:18200").rstrip("/"))
    ap.add_argument("--out", default="")
    ap.add_argument("--fixture-smoke", action="store_true", help="Only generate & open fixtures (P01,P06,P09) without running kv-dive")
    args = ap.parse_args()

    out_path = Path(args.out) if args.out else (REPO / "benchmarks" / "results" / f"public-win-v1-{args.label}.json")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    sandbox = Path(tempfile.mkdtemp(prefix="kvpub_"))
    today = datetime.date.today()
    all_tasks = build_tasks(sandbox, today)

    if args.tasks:
        wanted = {t.strip() for t in args.tasks.split(",") if t.strip()}
        selected = [t for t in all_tasks if t["id"] in wanted]
    else:
        selected = all_tasks

    if args.fixture_smoke:
        print(f"FIXTURE SMOKE in {sandbox} for {[t['id'] for t in selected]}", flush=True)
        try:
            for tc in selected:
                tc["setup"]()
                wins = [w for w in list_windows() if w["name"] in ("excel", "winword", "powerpnt", "explorer")]
                print(f"  {tc['id']} opened windows: {[(w['name'], w['title']) for w in wins]}", flush=True)
                ok_pre, obs_pre = tc["verify"]("", {})
                print(f"  {tc['id']} unmodified verify -> pass={ok_pre} (MUST be False) | {obs_pre}", flush=True)
                assert not ok_pre, f"Unmodified {tc['id']} unexpectedly passed!"
            print("FIXTURE_SMOKE_ALL_CLEAN=True", flush=True)
        finally:
            close_processes_cleanly(["EXCEL", "WINWORD", "POWERPNT", "Notepad", "CalculatorApp"])
            close_sandbox_explorers("kvpub_")
            shutil.rmtree(sandbox, ignore_errors=True)
        return 0

    mem_before = read_system_memory()
    engine = RustEvalEngine(Path(args.bin), REPO)
    results: list[dict[str, Any]] = []
    warmup_ms = 0
    duplex_active = False
    lanes_summary: dict[str, Any] = {}

    def save_checkpoint(mem_after_snap: dict[str, Any] | None = None) -> dict[str, Any]:
        times = [r["totalMs"] for r in results]
        ttfas = [r["ttfaMs"] for r in results if r.get("ttfaMs") is not None]
        kv_p = sum(r.get("kvPromptTokens", 0) for r in results)
        kv_r = sum(r.get("kvReusedTokens", 0) for r in results)
        by_track: dict[str, dict[str, Any]] = {}
        for r in results:
            t = by_track.setdefault(r["track"], {"passed": 0, "total": 0, "wallMs": 0})
            t["total"] += 1
            if r["pass"]:
                t["passed"] += 1
            t["wallMs"] += r["totalMs"]
        summary = {
            "passed": sum(1 for r in results if r["pass"]),
            "total": len(results),
            "totalWallMs": sum(times),
            "medianMs": round(pct(times, 0.5)),
            "p90Ms": round(pct(times, 0.9)),
            "medianTtfaMs": round(pct(ttfas, 0.5)) if ttfas else 0,
            "p90TtfaMs": round(pct(ttfas, 0.9)) if ttfas else 0,
            "overallKvHitRate": (kv_r / kv_p) if kv_p > 0 else 0.0,
            "kvPrefillTotalMs": sum(r.get("kvPrefillMs", 0) for r in results),
            "kvEvictionsTotal": sum(r.get("kvEvictions", 0) for r in results),
            "visualCallsTotal": sum(r.get("visualCalls", 0) for r in results),
            "compactCallsTotal": sum(r.get("compactCalls", 0) for r in results),
            "agentCallsTotal": sum(r.get("agentCalls", 0) for r in results),
            "prewarmHitsTotal": sum(1 for r in results if r.get("prewarmHit")),
            "duplexActive": duplex_active,
            "simSpeechMs": args.simulate_speech_ms,
            "byTrack": by_track,
            "lanes": lanes_summary,
            "memBefore": mem_before,
            "memAfter": mem_after_snap or read_system_memory(),
        }
        report = {
            "suite": "public-win-v1",
            "label": args.label,
            "at": datetime.datetime.now().isoformat(),
            "pauseMs": args.pause_ms,
            "warmupMs": warmup_ms,
            "summary": summary,
            "results": results,
        }
        out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        return summary

    try:
        wr = engine.warm()
        warmup_ms = wr.get("warmup_ms", 0)
        duplex_active = bool(wr.get("duplex"))
        print(
            f"WARMED in {warmup_ms}ms | duplex={duplex_active} | simSpeechMs={args.simulate_speech_ms} | "
            f"RAM free={mem_before.get('freeRamMb')}MB strataWS={mem_before.get('strataWsMb')}MB VRAM={mem_before.get('vram')}",
            flush=True,
        )

        for i, tc in enumerate(selected):
            if i > 0 and args.pause_ms > 0:
                time.sleep(args.pause_ms / 1000.0)
            engine.reset()
            kv_before = fetch_kv_requests(args.kvmem_url)
            seen_ids = {r.get("id") for r in kv_before}

            tc["setup"]()
            prewarm_info = None
            if args.simulate_speech_ms > 0 and tc.get("prewarm"):
                try:
                    sp = engine.speech_start(False)
                    prewarm_info = sp.get("info")
                    used_ms = (prewarm_info or {}).get("uia_ms", 0) + (prewarm_info or {}).get("prefill_ms", 0)
                    wait_left = max(0, args.simulate_speech_ms - used_ms)
                    if wait_left > 0:
                        time.sleep(min(wait_left, 600) / 1000.0)
                except Exception:
                    pass

            t0 = time.monotonic()
            outcome: dict[str, Any] = {}
            err_msg: str | None = None
            need_restart = False
            try:
                hard_timeout = max(210.0, float(tc["timeout_s"]) + 90.0)
                outcome = engine.run(tc["spoken"], timeout_s=hard_timeout)
            except TimeoutError as e:
                err_msg = str(e)
                need_restart = True
            except Exception as e:
                err_msg = str(e)
                need_restart = True
            total_ms = round((time.monotonic() - t0) * 1000)

            if need_restart:
                print(f"  [RESTARTING kv-dive after {tc['id']} error: {err_msg}]", flush=True)
                engine.close()
                engine = RustEvalEngine(Path(args.bin), REPO)
                try:
                    engine.warm()
                except Exception as we:
                    print(f"  [REWARM WARN: {we}]", flush=True)

            time.sleep(0.8)
            kv_after = fetch_kv_requests(args.kvmem_url)
            new_reqs = [r for r in kv_after if r.get("id") not in seen_ids]
            kv_prompt = sum(r.get("prompt_tokens", 0) or 0 for r in new_reqs)
            kv_reused = sum(r.get("actual_cached_tokens", 0) or 0 for r in new_reqs)
            kv_prefill = round(sum(r.get("prefill_compute_ms", 0) or 0 for r in new_reqs))
            kv_decode = round(sum(r.get("decode_ms", 0) or 0 for r in new_reqs))

            reply = (outcome.get("reply") or "")
            step_list = outcome.get("steps") or []
            metrics = {
                "route": outcome.get("route"),
                "turnMode": outcome.get("turn_mode"),
                "ttfaMs": outcome.get("ttfa_ms"),
                "actionsDispatched": outcome.get("actions_dispatched", 0),
                "compactCalls": outcome.get("compact_calls", 0),
                "compactFinalHits": outcome.get("compact_final_hits", 0),
                "visualCalls": outcome.get("visual_calls", 0),
                "agentCalls": outcome.get("agent_calls", 0),
                "verify": outcome.get("verify"),
                "fileResult": outcome.get("file_result"),
                "prewarmHit": bool(outcome.get("prewarm_hit")),
                "prewarmInfo": prewarm_info,
                "kvEvictions": outcome.get("kv_evictions", 0),
                "steps": len(step_list),
                "stepList": step_list,
                "kvRequests": len(new_reqs),
                "kvPromptTokens": kv_prompt,
                "kvReusedTokens": kv_reused,
                "kvPrefillMs": kv_prefill,
                "kvDecodeMs": kv_decode,
                "cancelled": bool(outcome.get("cancelled")),
            }

            if err_msg:
                passed, obs = False, f"err:{err_msg}"
            else:
                try:
                    passed, obs = tc["verify"](reply, metrics)
                except Exception as e:
                    passed, obs = False, f"verify-err:{e}"

            results.append({
                "id": tc["id"],
                "track": tc["track"],
                "source": tc["source"],
                "name": tc["name"],
                "spoken": tc["spoken"],
                "pass": bool(passed),
                "totalMs": total_ms,
                **metrics,
                "obs": obs,
                "reply": reply[:240],
                "error": err_msg,
            })
            hit_pct = round((kv_reused / kv_prompt) * 100) if kv_prompt > 0 else 0
            ttfa_s = f"{metrics['ttfaMs'] / 1000:.2f}s" if metrics["ttfaMs"] is not None else "-"
            print(
                f"{tc['id']} [{'PASS' if passed else 'FAIL'}] {total_ms/1000:.2f}s (ttfa={ttfa_s}) | "
                f"{tc['track']} route={metrics['route']} steps={metrics['steps']} cmp={metrics['compactCalls']} "
                f"vis={metrics['visualCalls']} ag={metrics['agentCalls']} kvHit={hit_pct}% prefill={kv_prefill/1000:.2f}s | {obs}",
                flush=True,
            )
            save_checkpoint()

        try:
            lanes_summary = engine.metrics().get("lanes", {})
        except Exception:
            lanes_summary = {}
    finally:
        engine.close()
        close_processes_cleanly(["EXCEL", "WINWORD", "POWERPNT", "Notepad", "CalculatorApp"])
        close_sandbox_explorers(sandbox.name)
        clear_office_autorecover()
        shutil.rmtree(sandbox, ignore_errors=True)

    mem_after = read_system_memory()
    summary = save_checkpoint(mem_after)
    print(
        f"SUMMARY public-win-v1: {summary['passed']}/{summary['total']} PASS | "
        f"total={summary['totalWallMs']/1000:.2f}s | median={summary['medianMs']/1000:.2f}s | "
        f"ttfaMed={summary['medianTtfaMs']/1000:.2f}s | kvHit={round(summary['overallKvHitRate']*100)}% "
        f"evict={summary['kvEvictionsTotal']} prefill={summary['kvPrefillTotalMs']/1000:.2f}s | "
        f"freeRAM={mem_after.get('freeRamMb')}MB | saved={out_path}",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
