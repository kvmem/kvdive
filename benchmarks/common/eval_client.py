"""Bounded `--eval-server` client, KVMem `/metrics` sampler, and resource profiler."""
from __future__ import annotations

import json
import os
from pathlib import Path
import statistics
import subprocess
import threading
import time
from typing import Any
import urllib.request


def default_kvdive_bin(repo_root: Path | None = None) -> Path:
    env_bin = os.environ.get("KVDIVE_BIN")
    if env_bin and Path(env_bin).is_file():
        return Path(env_bin)
    rt = Path.home() / "kvdive-runtime" / "kv-dive"
    if rt.is_file():
        return rt
    if repo_root is not None:
        rel = repo_root / "target" / "release" / "kv-dive"
        if rel.is_file():
            return rel
    return Path("kv-dive")


class EvalServerClient:
    """Thread-safe bounded client for `kv-dive --eval-server`."""

    def __init__(
        self,
        bin_path: Path,
        env: dict[str, str],
        extra_args: list[str] | None = None,
        stderr_path: Path | None = None,
    ):
        self.bin_path = Path(bin_path)
        self.env = dict(env)
        cmd = [str(self.bin_path), "--eval-server"]
        if extra_args:
            cmd.extend(extra_args)
        self._stderr_fp = open(stderr_path, "w", encoding="utf-8") if stderr_path else None
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._stderr_fp if self._stderr_fp else subprocess.DEVNULL,
            text=True,
            env=self.env,
            bufsize=1,
        )

    def send(self, payload: dict[str, Any], timeout_s: float = 120.0) -> dict[str, Any]:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()

        res: dict[str, Any] = {}
        err: list[Exception] = []

        def _reader() -> None:
            try:
                assert self.proc.stdout
                line = self.proc.stdout.readline()
                if not line:
                    err.append(RuntimeError("kv-dive --eval-server closed stdout"))
                    return
                res["data"] = json.loads(line)
            except Exception as exc:  # pragma: no cover
                err.append(exc)

        t = threading.Thread(target=_reader, daemon=True)
        t.start()
        t.join(timeout=timeout_s)
        if t.is_alive():
            self.kill()
            return {"ok": False, "timeout": True, "error": f"eval-server timeout after {timeout_s:.1f}s"}
        if err:
            return {"ok": False, "error": str(err[0])}
        return res.get("data", {"ok": False, "error": "empty response"})

    def warm(self, timeout_s: float = 60.0) -> dict[str, Any]:
        return self.send({"cmd": "warm"}, timeout_s=timeout_s)

    def reset(self, timeout_s: float = 15.0) -> dict[str, Any]:
        return self.send({"cmd": "reset"}, timeout_s=timeout_s)

    def run(self, spoken: str, timeout_s: float = 120.0) -> dict[str, Any]:
        return self.send({"cmd": "run", "spoken": spoken}, timeout_s=timeout_s)

    def run_async(self, spoken: str, timeout_s: float = 15.0) -> dict[str, Any]:
        return self.send({"cmd": "run_async", "spoken": spoken}, timeout_s=timeout_s)

    def wait(self, timeout_s: float = 120.0) -> dict[str, Any]:
        return self.send({"cmd": "wait"}, timeout_s=timeout_s)

    def preview(self, text: str, timeout_s: float = 10.0) -> dict[str, Any]:
        return self.send({"cmd": "preview", "text": text}, timeout_s=timeout_s)

    def speech_start(self, wait: bool = True, timeout_s: float = 30.0) -> dict[str, Any]:
        return self.send({"cmd": "speech_start", "wait": wait}, timeout_s=timeout_s)

    def interrupt(self, reason: str = "bench_interrupt", timeout_s: float = 15.0) -> dict[str, Any]:
        return self.send({"cmd": "interrupt", "reason": reason}, timeout_s=timeout_s)

    def set_confirm_mode(self, mode: str, clear: bool = True, timeout_s: float = 10.0) -> dict[str, Any]:
        return self.send({"cmd": "set_confirm_mode", "mode": mode, "clear": clear}, timeout_s=timeout_s)

    def confirm_stats(self, timeout_s: float = 10.0) -> dict[str, Any]:
        return self.send({"cmd": "confirm_stats"}, timeout_s=timeout_s)

    def close(self) -> None:
        try:
            if self.proc.poll() is None:
                self.send({"cmd": "quit"}, timeout_s=3.0)
        except Exception:
            pass
        self.kill()

    def kill(self) -> None:
        try:
            if self.proc.poll() is None:
                self.proc.terminate()
                self.proc.wait(timeout=2.0)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass
        if self._stderr_fp is not None:
            try:
                self._stderr_fp.close()
            except Exception:
                pass
            self._stderr_fp = None


class KvMemMetricsSampler:
    """Snapshots KVMem `/metrics` & `/v1/kv/capabilities` and attributes request deltas."""

    def __init__(self, base_url: str | None = None):
        raw = base_url or os.environ.get("KVMEM_URL") or os.environ.get("DIVE_KVMEM_URL") or "http://127.0.0.1:18200"
        self.base_url = raw.rstrip("/")

    def _get_json(self, path: str, timeout_s: float = 3.0) -> dict[str, Any]:
        try:
            with urllib.request.urlopen(f"{self.base_url}{path}", timeout=timeout_s) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except Exception:
            return {}

    def capabilities(self) -> dict[str, Any]:
        return self._get_json("/v1/kv/capabilities")

    def snapshot_requests(self) -> list[dict[str, Any]]:
        data = self._get_json("/metrics")
        reqs = data.get("requests")
        if isinstance(reqs, list):
            return reqs
        reqs = data.get("recent_requests")
        return reqs if isinstance(reqs, list) else []

    @staticmethod
    def _req_key(r: dict[str, Any]) -> tuple[Any, ...]:
        return (
            r.get("id"),
            r.get("ts"),
            r.get("timestamp"),
            r.get("prompt_tokens"),
            r.get("output_tokens"),
            r.get("total_ms"),
        )

    def diff(self, before: list[dict[str, Any]], after: list[dict[str, Any]]) -> dict[str, Any]:
        # KVMem `/metrics["requests"]` is a newest-first ring buffer where each request has a unique `id`.
        # Match by unique id set when available, falling back to tuple key set.
        before_ids = {r.get("id") for r in before if r.get("id")}
        if before_ids:
            new_reqs = [r for r in after if r.get("id") and r.get("id") not in before_ids]
        else:
            before_keys = {self._req_key(r) for r in before}
            new_reqs = [r for r in after if self._req_key(r) not in before_keys]

        llm_calls = len(new_reqs)
        prompt_tok = 0
        cached_tok = 0
        max_prompt = 0
        errors = 0
        llm_ms_total = 0.0
        kvmem_ms_vals: list[float] = []
        expert_hits: list[float] = []
        for r in new_reqs:
            pt = int(r.get("prompt_tokens") or r.get("prompt_total") or 0)
            ct = int(
                r.get("reused")
                if r.get("reused") is not None
                else (
                    r.get("actual_cached_tokens")
                    if r.get("actual_cached_tokens") is not None
                    else (r.get("cached_tokens") or r.get("reused_tokens") or 0)
                )
            )
            prompt_tok += pt
            cached_tok += min(pt, ct) if pt > 0 else 0
            if pt > max_prompt:
                max_prompt = pt
            finish = str(r.get("finish") or "").lower()
            status = str(r.get("status") or "").lower()
            if r.get("error") or finish == "error" or status == "error":
                errors += 1
            if r.get("total_ms") is not None:
                llm_ms_total += float(r["total_ms"])
            elif r.get("elapsed_ms") is not None:
                llm_ms_total += float(r["elapsed_ms"])
            elif r.get("prompt_ms") is not None or r.get("decode_ms") is not None:
                llm_ms_total += float(r.get("prompt_ms") or 0.0) + float(r.get("decode_ms") or 0.0)
            elif r.get("duration_s") is not None:
                llm_ms_total += float(r["duration_s"]) * 1000.0
            if r.get("kvmem_ms") is not None:
                kvmem_ms_vals.append(float(r["kvmem_ms"]))
            if r.get("hit_rate") is not None:
                expert_hits.append(float(r["hit_rate"]) * 100.0)
            elif r.get("expert_hit_rate") is not None:
                expert_hits.append(float(r["expert_hit_rate"]) * 100.0)
            elif r.get("expert_hit_pct") is not None:
                expert_hits.append(float(r["expert_hit_pct"]))

        kv_reuse_pct = round((cached_tok / prompt_tok) * 100.0, 1) if prompt_tok > 0 else 0.0
        return {
            "llm_calls": llm_calls,
            "kvmem_errors": errors,
            "prompt_tokens": prompt_tok,
            "cached_tokens": cached_tok,
            "max_prompt_tokens": max_prompt,
            "kv_reuse_pct": kv_reuse_pct,
            "llm_ms": round(llm_ms_total, 1),
            "kvmem_ms_median": round(statistics.median(kvmem_ms_vals), 2) if kvmem_ms_vals else 0.0,
            "expert_hit_pct": round(statistics.mean(expert_hits), 1) if expert_hits else 0.0,
        }


class ResourceSampler:
    """Captures host load1, GPU VRAM MiB (nvidia-smi), and KV-Dive / KVMem RSS MiB."""

    @staticmethod
    def load1() -> float:
        try:
            return round(float(Path("/proc/loadavg").read_text().split()[0]), 2)
        except Exception:
            try:
                return round(float(os.getloadavg()[0]), 2)
            except Exception:
                return 0.0

    @staticmethod
    def gpu_vram_mib() -> int:
        try:
            out = subprocess.check_output(
                ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=3.0,
            )
            vals = [int(line.strip()) for line in out.splitlines() if line.strip().isdigit()]
            return max(vals) if vals else 0
        except Exception:
            return 0

    @staticmethod
    def process_rss_mib(names: tuple[str, ...] = ("kv-dive", "strata-poly", "strata-vision")) -> dict[str, int]:
        result: dict[str, int] = {}
        try:
            out = subprocess.check_output(
                ["ps", "-eo", "comm=,rss="],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=3.0,
            )
            for line in out.splitlines():
                parts = line.split()
                if len(parts) < 2:
                    continue
                comm, rss_kb = parts[0], parts[1]
                if comm in names and rss_kb.isdigit():
                    result[comm] = result.get(comm, 0) + int(rss_kb) // 1024
        except Exception:
            pass
        return result

    def snapshot(self) -> dict[str, Any]:
        return {
            "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "load1": self.load1(),
            "gpu_vram_mib": self.gpu_vram_mib(),
            "rss_mib": self.process_rss_mib(),
        }
