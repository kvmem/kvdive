import threading
import time
import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import codesign


class FakeEngine:
    def __init__(self, delay_s: float = 0.05, reused: int = 0):
        self.delay_s = delay_s
        self.reused = reused
        self.last = {}
        self.calls = []
        self.aborted = False

    def generate(self, ids, max_new, sampling, cancel, embeddings=None, prefill_only=False):
        self.calls.append((len(ids), max_new, prefill_only))
        t0 = time.perf_counter()
        deadline = t0 + self.delay_s
        done = False
        try:
            while time.perf_counter() < deadline:
                if cancel.is_set():
                    self.aborted = True
                    return
                time.sleep(0.005)
                yield None
            done = True
            self.last = {
                "reused": self.reused,
                "prompt_ms": (time.perf_counter() - t0) * 1000.0,
            }
        finally:
            if not done:
                self.aborted = True


class FakeService:
    def __init__(self, engine: FakeEngine):
        self.engine = engine
        self.fifo = threading.Lock()
        self.duplex = codesign.DuplexCoordinator()
        self.pin_preempt = threading.Event()
        self.real_requests_pending = 0


class DuplexCodesignTests(unittest.TestCase):
    def test_background_prefill_skips_immediately_when_busy(self):
        svc = FakeService(FakeEngine(delay_s=0.1))
        svc.fifo.acquire()
        try:
            opts = svc.duplex.parse_options(
                {"kv_priority": "background", "prefill_only": True, "prompt_cache_key": "dive-compact"}
            )
            res = codesign.run_duplex_prefill(svc, [1] * 256, opts, threading.Event())
            self.assertEqual(res["status"], "skipped_busy")
            self.assertEqual(svc.engine.calls, [])
            self.assertEqual(svc.duplex.capabilities_payload()["stats"]["bg_skipped_busy"], 1)
        finally:
            svc.fifo.release()

    def test_interactive_preempts_in_flight_background_prefill(self):
        eng = FakeEngine(delay_s=0.4)
        svc = FakeService(eng)
        bg_opts = svc.duplex.parse_options(
            {"kv_priority": "background", "prefill_only": True, "prompt_cache_key": "dive-compact"}
        )
        bg_res = {}

        def run_bg():
            bg_res.update(codesign.run_duplex_prefill(svc, [1] * 300, bg_opts, threading.Event()))

        t = threading.Thread(target=run_bg)
        t.start()
        time.sleep(0.04)
        inter_opts = svc.duplex.parse_options({"kv_priority": "interactive", "prompt_cache_key": "dive-fast"})
        with svc.duplex.admit(inter_opts, threading.Event()) as meta:
            self.assertEqual(meta["preempted_bg"], 1)
        t.join(timeout=1.0)
        self.assertTrue(eng.aborted)
        self.assertEqual(bg_res["status"], "preempted")

    def test_interrupt_cancels_active_interactive_in_milliseconds(self):
        coord = codesign.DuplexCoordinator()
        inter_ev = threading.Event()
        opts = coord.parse_options({"kv_priority": "interactive", "prompt_cache_key": "dive-compact"})
        with coord.admit(opts, inter_ev):
            res = coord.interrupt(scope="all", reason="barge_in")
            self.assertTrue(res["ok"])
            self.assertEqual(res["cancelled"], 1)
            self.assertLess(res["elapsed_ms"], 50.0)
            self.assertTrue(inter_ev.is_set())

    def test_pin_registry_tracks_hits_and_evictions(self):
        eng = FakeEngine(delay_s=0.01, reused=0)
        svc = FakeService(eng)
        opts = svc.duplex.parse_options(
            {"kv_priority": "background", "prefill_only": True, "kv_pin": True, "prompt_cache_key": "dive-fast"}
        )
        r1 = codesign.run_duplex_prefill(svc, [7] * 128, opts, threading.Event())
        self.assertEqual(r1["status"], "prefilled")
        self.assertTrue(r1["pinned"])
        self.assertFalse(r1["evicted"])

        eng.reused = 120
        r2 = codesign.run_duplex_prefill(svc, [7] * 128, opts, threading.Event())
        self.assertEqual(r2["cached_tokens"], 120)
        self.assertFalse(r2["evicted"])

        eng.reused = 0
        r3 = codesign.run_duplex_prefill(svc, [7] * 128, opts, threading.Event())
        self.assertTrue(r3["evicted"])
        caps = svc.duplex.capabilities_payload()
        self.assertEqual(caps["stats"]["pinned_hits"], 1)
        self.assertEqual(caps["stats"]["pinned_evictions"], 1)

    def test_vision_preencode_runs_lock_free_on_cpu(self):
        class FakeVision:
            cpu_only = True

            def __init__(self):
                self.calls = []

            def encode(self, url):
                self.calls.append(url)
                return ("shm", 512)

        svc = FakeService(FakeEngine())
        svc.vision = FakeVision()
        svc.fifo.acquire()
        try:
            res = codesign.run_vision_preencode(svc, "data:image/png;base64,AAA")
            self.assertTrue(res["ok"])
            self.assertFalse(res["preempted"])
            self.assertTrue(res["on_cpu"])
            self.assertEqual(res["tokens"], 512)
            caps = svc.duplex.capabilities_payload(vision_preencode=True)
            self.assertIn("vision_preencode", caps["features"])
            self.assertEqual(caps["stats"]["vision_preencodes"], 1)
        finally:
            svc.fifo.release()

    def test_vision_preencode_yields_when_gpu_busy(self):
        class FakeGpuVision:
            cpu_only = False
            on_cpu = False

            def encode(self, url):
                raise AssertionError("GPU vision should not run while fifo is held")

        svc = FakeService(FakeEngine())
        svc.vision = FakeGpuVision()
        svc.fifo.acquire()
        try:
            res = codesign.run_vision_preencode(svc, "data:image/png;base64,AAA")
            self.assertTrue(res["ok"])
            self.assertTrue(res["preempted"])
            self.assertFalse(res["on_cpu"])
        finally:
            svc.fifo.release()

    def test_priority_fifo_lock_interactive_jumps_ahead_of_default_waiter(self):
        lock = codesign.PriorityFifoLock()
        coord = codesign.DuplexCoordinator()
        coord.attach_fifo_lock(lock)
        order = []
        started = threading.Event()

        lock.acquire()

        def external_worker():
            opts = coord.parse_options({})
            with coord.admit(opts, threading.Event()):
                started.set()
                with lock:
                    order.append("external")

        def fast_brain():
            started.wait(timeout=1.0)
            time.sleep(0.03)
            opts = coord.parse_options({"kv_priority": "interactive", "kv_pin": True})
            with coord.admit(opts, threading.Event()):
                with lock:
                    order.append("fast_brain")

        t_ext = threading.Thread(target=external_worker)
        t_fast = threading.Thread(target=fast_brain)
        t_ext.start()
        t_fast.start()
        time.sleep(0.09)
        lock.release()
        t_ext.join(timeout=2.0)
        t_fast.join(timeout=2.0)

        self.assertEqual(order, ["fast_brain", "external"])
        self.assertGreaterEqual(coord.capabilities_payload()["stats"]["priority_fastlane_jumps"], 1)

    def test_priority_fifo_lock_timeout_and_nonblocking(self):
        lock = codesign.PriorityFifoLock()
        self.assertTrue(lock.acquire(blocking=False))
        self.assertFalse(lock.acquire(blocking=False))
        t0 = time.perf_counter()
        self.assertFalse(lock.acquire(timeout=0.04))
        self.assertGreaterEqual(time.perf_counter() - t0, 0.03)
        lock.release()
        self.assertTrue(lock.acquire(blocking=False))
        lock.release()

    def test_fast_interrupt_preserves_external_tenant_while_cancelling_fast_and_bg(self):
        coord = codesign.DuplexCoordinator()
        ext_ev = threading.Event()
        fast_ev = threading.Event()
        bg_ev = threading.Event()
        ext_opts = coord.parse_options({})  # unlabelled external caller (e.g. slow-brain Web UI / worker)
        fast_opts = coord.parse_options({"kv_priority": "interactive", "prompt_cache_key": "dive-agent"})
        bg_opts = coord.parse_options({"kv_priority": "background", "prefill_only": True})
        self.assertEqual(ext_opts.tenant, "external")
        self.assertEqual(fast_opts.tenant, "fast")
        self.assertEqual(bg_opts.tenant, "background")

        with coord.admit(ext_opts, ext_ev), coord.admit(fast_opts, fast_ev), coord.admit(bg_opts, bg_ev):
            caps_mid = coord.capabilities_payload()
            self.assertIn("tenant_isolation", caps_mid["features"])
            self.assertEqual(caps_mid["active"]["external"], 1)
            self.assertEqual(caps_mid["active"]["fast"], 1)
            self.assertEqual(caps_mid["active"]["background"], 1)
            self.assertEqual(caps_mid["active"]["interactive"], 2)

            res = coord.interrupt(scope="fast", reason="steer_override")
            self.assertTrue(res["ok"])
            self.assertEqual(res["scope"], "fast")
            self.assertEqual(res["cancelled"], 2)
            self.assertEqual(res["protected_external"], 1)
            self.assertTrue(fast_ev.is_set())
            self.assertTrue(bg_ev.is_set())
            self.assertFalse(ext_ev.is_set(), "fast-scoped interrupt must NEVER cancel external tenant")
            self.assertTrue(coord.bg_preempt.is_set(), "bg_preempt stays set while external tenant is active")

        caps_end = coord.capabilities_payload()
        self.assertEqual(caps_end["stats"]["external_protected_interrupts"], 1)
        self.assertFalse(coord.bg_preempt.is_set())

    def test_priority_interrupt_preempts_fast_without_killing_external_tenant(self):
        coord = codesign.DuplexCoordinator()
        ext_ev = threading.Event()
        fast_ev = threading.Event()
        steer_ev = threading.Event()
        ext_opts = coord.parse_options({})
        fast_opts = coord.parse_options({"kv_priority": "interactive", "prompt_cache_key": "dive-fast"})
        steer_opts = coord.parse_options({"kv_priority": "interrupt", "prompt_cache_key": "dive-agent"})

        with coord.admit(ext_opts, ext_ev), coord.admit(fast_opts, fast_ev):
            with coord.admit(steer_opts, steer_ev) as meta:
                self.assertEqual(meta["tenant"], "fast")
                self.assertEqual(meta["preempted_fast"], 1)
                self.assertEqual(meta["protected_external"], 1)
                self.assertTrue(fast_ev.is_set())
                self.assertFalse(ext_ev.is_set(), "kv_priority=interrupt must NEVER abort external tenant")
                self.assertFalse(steer_ev.is_set())

    def test_scope_all_interrupt_cancels_all_tenants(self):
        coord = codesign.DuplexCoordinator()
        ext_ev = threading.Event()
        fast_ev = threading.Event()
        with coord.admit(coord.parse_options({}), ext_ev), coord.admit(
            coord.parse_options({"kv_priority": "interactive"}), fast_ev
        ):
            res = coord.interrupt(scope="all", reason="emergency_stop")
            self.assertEqual(res["scope"], "all")
            self.assertEqual(res["cancelled"], 2)
            self.assertTrue(ext_ev.is_set())
            self.assertTrue(fast_ev.is_set())

    def test_background_prefill_skips_when_external_tenant_active(self):
        svc = FakeService(FakeEngine(delay_s=0.1))
        ext_ev = threading.Event()
        with svc.duplex.admit(svc.duplex.parse_options({}), ext_ev):
            bg_opts = svc.duplex.parse_options(
                {"kv_priority": "background", "prefill_only": True, "prompt_cache_key": "dive-agent-live"}
            )
            res = codesign.run_duplex_prefill(svc, [1] * 256, bg_opts, threading.Event())
            self.assertEqual(res["status"], "skipped_busy")
            self.assertEqual(svc.engine.calls, [])

    def test_header_cache_key_injects_only_when_missing_and_keeps_external_tenant(self):
        req = {"model": "qwen4-35b-a3b", "messages": [{"role": "user", "content": "hi"}]}
        applied = codesign.apply_header_cache_key(req, {"X-KV-Cache-Key": "ext-worker"})
        self.assertEqual(applied, "ext-worker")
        self.assertEqual(req["prompt_cache_key"], "ext-worker")
        opts = codesign.DuplexCoordinator.parse_options(req)
        self.assertEqual(opts.tenant, "external")
        self.assertEqual(opts.slot_key, "ext-worker")
        self.assertFalse(opts.explicit)

        # Must never override an explicit prompt_cache_key in request body
        req2 = {"prompt_cache_key": "dive-agent"}
        applied2 = codesign.apply_header_cache_key(req2, {"X-KV-Cache-Key": "ext-worker"})
        self.assertEqual(applied2, "dive-agent")
        self.assertEqual(req2["prompt_cache_key"], "dive-agent")

        # Content-addressed fallback for anonymous external clients with tools/long system prompt
        req3 = {
            "model": "qwen4-35b-a3b",
            "tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [
                {"role": "system", "content": "You are a coding worker."},
                {"role": "user", "content": "task 1"},
            ],
        }
        req4 = {
            "model": "qwen4-35b-a3b",
            "tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [
                {"role": "system", "content": "You are a coding worker."},
                {"role": "user", "content": "task 2"},
            ],
        }
        k3 = codesign.apply_header_cache_key(req3, {})
        k4 = codesign.apply_header_cache_key(req4, {})
        self.assertTrue(k3.startswith("ext-"))
        self.assertEqual(k3, k4)
        self.assertEqual(codesign.DuplexCoordinator.parse_options(req3).tenant, "external")


if __name__ == "__main__":
    unittest.main()
