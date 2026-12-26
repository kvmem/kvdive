"""Linux X11 desktop lifecycle & bench-hygiene orphan auditing helpers."""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import time


FIREFOX_USER_JS = """
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("datareporting.policy.firstRunURL", "");
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("trailhead.firstrun.didSeeAboutWelcome", true);
user_pref("browser.newtabpage.enabled", false);
user_pref("browser.translations.automaticallyPopup", false);
user_pref("network.proxy.type", 0);
""".strip() + "\n"


def ensure_x11_env(base_env: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(base_env if base_env is not None else os.environ)
    if not env.get("DISPLAY"):
        for disp in (":1", ":0"):
            sock = Path(f"/tmp/.X11-unix/X{disp.lstrip(':')}")
            if sock.exists():
                env["DISPLAY"] = disp
                break
        else:
            env["DISPLAY"] = ":0"
    if not env.get("XAUTHORITY"):
        uid = os.getuid() if hasattr(os, "getuid") else 1000
        for cand in (
            Path(f"/run/user/{uid}/gdm/Xauthority"),
            Path.home() / ".Xauthority",
        ):
            if cand.is_file():
                env["XAUTHORITY"] = str(cand)
                break
    if not env.get("DBUS_SESSION_BUS_ADDRESS") and hasattr(os, "getuid"):
        bus = Path(f"/run/user/{os.getuid()}/bus")
        if bus.exists():
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={bus}"
    env.setdefault("GTK_MODULES", "gail:atk-bridge")
    env.setdefault("ACCESSIBILITY_ENABLED", "1")
    return env


def wait_for_window(title_token: str, env: dict[str, str], timeout_s: float = 18.0) -> str | None:
    deadline = time.perf_counter() + timeout_s
    tok = title_token.lower()
    while time.perf_counter() < deadline:
        res = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
        for line in res.stdout.splitlines():
            parts = line.split(None, 3)
            if len(parts) >= 4 and tok in parts[3].lower():
                return parts[0]
        time.sleep(0.15)
    return None


def close_windows_matching(tokens: list[str], env: dict[str, str], wait_s: float = 3.0) -> None:
    low_toks = [t.lower() for t in tokens]
    res = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
    for line in res.stdout.splitlines():
        parts = line.split(None, 3)
        if len(parts) >= 4 and any(t in parts[3].lower() for t in low_toks):
            subprocess.run(
                ["wmctrl", "-ic", parts[0]],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
    deadline = time.perf_counter() + wait_s
    while time.perf_counter() < deadline:
        res2 = subprocess.run(["wmctrl", "-l"], env=env, capture_output=True, text=True)
        still = any(
            len(line.split(None, 3)) >= 4
            and any(t in line.split(None, 3)[3].lower() for t in low_toks)
            for line in res2.stdout.splitlines()
        )
        if not still:
            break
        time.sleep(0.15)


def launch_firefox(
    url: str,
    title_token: str,
    profile_name: str,
    env: dict[str, str],
    maximize: bool = True,
    extra_user_js: str = "",
) -> tuple[subprocess.Popen, Path]:
    snap_common = Path.home() / "snap" / "firefox" / "common"
    if snap_common.is_dir():
        prof = snap_common / f"kvdive-bench-{profile_name}"
    else:
        prof = Path("/tmp") / f"kvdive-bench-{profile_name}"
    shutil.rmtree(prof, ignore_errors=True)
    prof.mkdir(parents=True, exist_ok=True)
    (prof / "user.js").write_text(FIREFOX_USER_JS + extra_user_js, encoding="utf-8")
    proc = subprocess.Popen(
        ["firefox", "--no-remote", "--profile", str(prof), "--new-window", url],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    wid = wait_for_window(title_token, env, timeout_s=20.0)
    if not wid:
        kill_proc(proc)
        raise RuntimeError(f"Firefox window matching {title_token!r} did not appear for {url}")
    subprocess.run(
        ["xdotool", "windowactivate", "--sync", wid],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if maximize:
        subprocess.run(
            ["wmctrl", "-i", "-r", wid, "-b", "add,maximized_vert,maximized_horz"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    time.sleep(1.2)
    return proc, prof


def kill_proc(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    if p.poll() is None:
        try:
            p.terminate()
            p.wait(timeout=2.5)
        except Exception:
            try:
                p.kill()
                p.wait(timeout=1.5)
            except Exception:
                pass


def audit_orphans(proc_names: list[str] | None = None) -> dict[str, int]:
    """Count exact executable name matches via `pgrep -x` (safe against shell cmdline self-matches)."""
    names = proc_names or ["kv-dive", "soffice.bin", "gedit", "gnome-calculator"]
    counts: dict[str, int] = {}
    for name in names:
        res = subprocess.run(["pgrep", "-x", name], capture_output=True, text=True)
        pids = [line.strip() for line in res.stdout.splitlines() if line.strip().isdigit()]
        counts[name] = len(pids)
    return counts
