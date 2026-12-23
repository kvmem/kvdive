"""KV-Dive x KVMem Full-Duplex Co-Design Coordinator.

Provides four thin, backwards-compatible serving-layer primitives on top of
KVMem's PolyStrata server without modifying the underlying inference binary:

1. Multi-Tenant Isolation & Preemptible Priority Admission (`kv_priority`: "interrupt" | "interactive" | "background", optional `kv_tenant`: "fast" | "external" | "background"):
   - Requests are isolated into 3 tenants: `fast` (explicit KV-Dive interactive/interrupt turns),
     `background` (disposable speculative `prefill_only`), and `external` (unlabelled slow-brain
     workers or Web UI sessions sharing the same GPU).
   - `background` speculative prefills yield immediately if any `fast` or `external` tenant is
     active (`skipped_busy`) and abort in milliseconds when higher-priority work arrives.
   - `interrupt` cancels ONLY active `fast` and `background` turns before acquiring the worker
     lock — it NEVER aborts in-flight `external` slow-brain turns.
2. Zero-Decode Speculative Prefill (`prefill_only: true`):
   - Runs `engine.generate(ids, 0, {}, cancel, prefill_only=True)` (`GEN 0 prefill=1`)
     on a full `kvmem.Prompt` (preserving `prompt_cache_key` owner & query span)
     so screen/UIA observations can be prefilled while the user is speaking.
3. Anchor Slot Pin Registry & Explicit Eviction Telemetry (`kv_pin: true`):
   - Tracks pinned anchor lanes (`dive-fast`, `dive-compact`, `dive-agent`), counts
     cache hits vs unexpected `cached_tokens == 0` evictions, and exposes live
     diagnostics via `GET /v1/kv/capabilities`.
4. Millisecond Scoped Server-Side Interrupt Endpoint (`POST /v1/kv/interrupt`):
   - Immediately aborts in-flight generation (`scope`: "background" | "fast" | "all")
     without waiting for TCP socket teardown; `scope="fast"` cancels fast-brain +
     background turns while protecting concurrent `external` slow-brain sessions.
"""
from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import heapq
import json
import threading
import time
from typing import Any


VALID_PRIORITIES = ("interrupt", "interactive", "background")
VALID_TENANTS = ("fast", "external", "background")


def apply_header_cache_key(req: Any, headers: Any) -> str:
    """Populate `req["prompt_cache_key"]` from `X-KV-Cache-Key` or a content-addressed
    fingerprint of `(model, tools, system_prompt)` when omitted by an external client.

    Allows unlabelled external clients (e.g. stock slow-brain workers or Web UIs that
    do not send `prompt_cache_key`) to reuse their shared system+tools KV prefix across
    invocations without modifying client code, while staying isolated in `tenant="external"`.
    """
    if not isinstance(req, dict):
        return ""
    if req.get("prompt_cache_key") or req.get("promptCacheKey"):
        return str(req.get("prompt_cache_key") or req.get("promptCacheKey"))
    kv_obj = req.get("kvmem")
    if isinstance(kv_obj, dict) and kv_obj.get("conversation_id"):
        return str(kv_obj["conversation_id"])
    raw = None
    if headers is not None:
        getter = getattr(headers, "get", None)
        if callable(getter):
            raw = getter("X-KV-Cache-Key") or getter("x-kv-cache-key")
    if isinstance(raw, str):
        key = raw.strip()
        if key and len(key.encode("utf-8")) <= 128:
            req["prompt_cache_key"] = key
            return key
    # Content-addressed fallback for anonymous external clients with a substantial static
    # system prompt or tool schema: lets repeated worker invocations reuse the warm KV prefix.
    msgs = req.get("messages")
    tools = req.get("tools")
    sys_text = ""
    if isinstance(msgs, list) and msgs:
        first = msgs[0]
        if isinstance(first, dict) and first.get("role") in ("system", "developer"):
            c = first.get("content")
            if isinstance(c, str):
                sys_text = c
            elif isinstance(c, list):
                sys_text = json.dumps(c, ensure_ascii=False, sort_keys=True)
    has_tools = isinstance(tools, list) and len(tools) > 0
    if has_tools or len(sys_text) >= 512:
        h = hashlib.sha256()
        h.update(str(req.get("model") or "").encode("utf-8"))
        h.update(b"\0")
        h.update(sys_text.encode("utf-8"))
        if has_tools:
            h.update(b"\0")
            h.update(json.dumps(tools, ensure_ascii=False, sort_keys=True).encode("utf-8"))
        key = f"ext-{h.hexdigest()[:12]}"
        req["prompt_cache_key"] = key
        return key
    return ""

# Queue ordering tiers for PriorityFifoLock (lower number = higher priority):
#   0 = interrupt (explicit barge-in)
#   1 = explicit interactive (KV-Dive fast brain / pinned latency-sensitive lane)
#   2 = default external callers (unlabelled slow-brain workers sharing the GPU)
#   3 = background (speculative prefill_only)
PRIO_INTERRUPT = 0
PRIO_FAST_INTERACTIVE = 1
PRIO_EXTERNAL_DEFAULT = 2
PRIO_BACKGROUND = 3


class PriorityFifoLock:
    """Drop-in replacement for `threading.Lock` with priority-ordered queue wakeup.

    Never aborts an in-flight holder; simply lets latency-sensitive fast-brain
    waiters (`prio <= 1`) jump ahead of queued external slow-brain turns (`prio == 2`)
    when the current GPU turn finishes.
    """

    def __init__(self) -> None:
        self._cond = threading.Condition(threading.Lock())
        self._locked = False
        self._seq = 0
        self._waiters: list[tuple[int, int]] = []
        self._live: set[int] = set()
        self._local = threading.local()
        self.fastlane_jumps = 0

    def get_thread_priority(self) -> int:
        return int(getattr(self._local, "priority", PRIO_EXTERNAL_DEFAULT))

    def set_thread_priority(self, prio: int) -> int:
        prev = self.get_thread_priority()
        self._local.priority = int(prio)
        return prev

    def _prune_head(self) -> None:
        while self._waiters and self._waiters[0][1] not in self._live:
            heapq.heappop(self._waiters)

    def acquire(self, blocking: bool = True, timeout: float = -1.0) -> bool:
        prio = self.get_thread_priority()
        with self._cond:
            self._prune_head()
            if not self._locked and (not self._waiters or prio < self._waiters[0][0]):
                self._locked = True
                return True
            if not blocking:
                return False
            # Count fast-brain jumps whenever an explicit interactive/interrupt turn
            # queues ahead of at least one waiting default/background worker turn.
            if prio <= PRIO_FAST_INTERACTIVE and any(
                w_prio >= PRIO_EXTERNAL_DEFAULT and w_seq in self._live
                for w_prio, w_seq in self._waiters
            ):
                self.fastlane_jumps += 1
            self._seq += 1
            my_seq = self._seq
            self._live.add(my_seq)
            heapq.heappush(self._waiters, (prio, my_seq))
            deadline = None if timeout is None or timeout < 0 else (time.monotonic() + timeout)
            try:
                while True:
                    self._prune_head()
                    if not self._locked and self._waiters and self._waiters[0][1] == my_seq:
                        heapq.heappop(self._waiters)
                        self._live.discard(my_seq)
                        self._locked = True
                        return True
                    if deadline is not None:
                        rem = deadline - time.monotonic()
                        if rem <= 0:
                            return False
                        self._cond.wait(rem)
                    else:
                        self._cond.wait()
            finally:
                if my_seq in self._live:
                    self._live.discard(my_seq)
                    self._prune_head()
                    if not self._locked and self._waiters:
                        self._cond.notify_all()

    def release(self) -> None:
        with self._cond:
            if not self._locked:
                raise RuntimeError("release unlocked PriorityFifoLock")
            self._locked = False
            self._prune_head()
            self._cond.notify_all()

    def __enter__(self) -> bool:
        return self.acquire(True)

    def __exit__(self, _exc_type: Any, _exc: Any, _tb: Any) -> None:
        self.release()


@dataclass(frozen=True)
class DuplexOptions:
    priority: str = "interactive"
    prefill_only: bool = False
    kv_pin: bool = False
    slot_key: str = ""
    reason: str = ""
    explicit: bool = False
    tenant: str = "external"


class CombinedEvent:
    """Thread-safe logical OR over multiple threading.Event cancel tokens."""

    def __init__(self, *events: Any):
        self._events = [e for e in events if e is not None]

    def is_set(self) -> bool:
        return any(e.is_set() for e in self._events)

    def set(self) -> None:
        if self._events:
            self._events[0].set()

    def wait(self, timeout: float | None = None) -> bool:
        if self.is_set():
            return True
        if not self._events:
            return False
        if len(self._events) == 1:
            return self._events[0].wait(timeout)
        deadline = None if timeout is None else (time.monotonic() + timeout)
        while True:
            if self.is_set():
                return True
            if deadline is not None:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return False
                step = min(0.01, rem)
            else:
                step = 0.01
            time.sleep(step)


class DuplexCoordinator:
    """Thread-safe scheduler & telemetry registry for full-duplex KV-Dive sessions."""

    CODESIGN_VERSION = 1
    FEATURES = [
        "priority_preempt",
        "priority_queue",
        "tenant_isolation",
        "prefill_only",
        "server_interrupt",
        "pin_registry",
        "duplex_telemetry",
    ]

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._vision_lock = threading.Lock()
        self._fifo_lock: PriorityFifoLock | None = None
        self.bg_preempt = threading.Event()
        self._bg_cancels: set[threading.Event] = set()
        self._fast_cancels: set[threading.Event] = set()
        self._external_cancels: set[threading.Event] = set()
        self._pinned_slots: dict[str, dict[str, Any]] = {}
        self._stats: dict[str, int] = {
            "bg_prefills": 0,
            "bg_skipped_busy": 0,
            "bg_preempted": 0,
            "interactive_prefills": 0,
            "interrupts": 0,
            "interrupt_cancelled_reqs": 0,
            "external_protected_interrupts": 0,
            "pinned_hits": 0,
            "pinned_evictions": 0,
            "vision_preencodes": 0,
            "priority_fastlane_jumps": 0,
        }

    def attach_fifo_lock(self, fifo_lock: PriorityFifoLock) -> None:
        self._fifo_lock = fifo_lock

    @staticmethod
    def queue_priority_for(opts: DuplexOptions) -> int:
        if opts.priority == "interrupt":
            return PRIO_INTERRUPT
        if opts.priority == "background" or opts.tenant == "background":
            return PRIO_BACKGROUND
        return PRIO_FAST_INTERACTIVE if opts.tenant == "fast" else PRIO_EXTERNAL_DEFAULT

    @staticmethod
    def parse_options(req: dict[str, Any], slot_key: str = "") -> DuplexOptions:
        if not isinstance(req, dict):
            return DuplexOptions(slot_key=slot_key, tenant="external")
        raw_prio = req.get("kv_priority")
        explicit = any(
            k in req
            for k in ("kv_priority", "prefill_only", "kv_pin", "kv_reason", "kv_tenant")
        )
        if raw_prio is None:
            priority = "interactive"
        else:
            if not isinstance(raw_prio, str) or raw_prio.lower() not in VALID_PRIORITIES:
                raise ValueError(
                    f"kv_priority must be one of {', '.join(VALID_PRIORITIES)}"
                )
            priority = raw_prio.lower()
        prefill_only = req.get("prefill_only", False)
        if not isinstance(prefill_only, bool):
            raise ValueError("prefill_only must be a boolean")
        kv_pin = req.get("kv_pin", False)
        if not isinstance(kv_pin, bool):
            raise ValueError("kv_pin must be a boolean")
        raw_tenant = req.get("kv_tenant")
        if raw_tenant is None:
            if priority == "background":
                tenant = "background"
            elif explicit:
                tenant = "fast"
            else:
                tenant = "external"
        else:
            if not isinstance(raw_tenant, str) or raw_tenant.lower() not in VALID_TENANTS:
                raise ValueError(
                    f"kv_tenant must be one of {', '.join(VALID_TENANTS)}"
                )
            tenant = raw_tenant.lower()
        reason = str(req.get("kv_reason") or "")[:64]
        return DuplexOptions(
            priority=priority,
            prefill_only=prefill_only,
            kv_pin=kv_pin,
            slot_key=slot_key or str(req.get("prompt_cache_key") or ""),
            reason=reason,
            explicit=explicit,
            tenant=tenant,
        )

    def has_interactive(self) -> bool:
        with self._lock:
            return bool(self._fast_cancels or self._external_cancels)

    def interrupt(self, scope: str = "all", reason: str = "api") -> dict[str, Any]:
        """Cancel active in-flight requests scoped by tenant.

        - `scope="background"`: cancels only speculative `background` prefills.
        - `scope="fast"`: cancels `fast` + `background` requests while protecting
          concurrent `external` slow-brain / Web UI requests sharing the GPU.
        - `scope="all"`: emergency global stop across all tenants.
        """
        t0 = time.perf_counter()
        raw_scope = str(scope or "all").lower()
        if raw_scope == "background":
            scope_norm = "background"
        elif raw_scope == "fast":
            scope_norm = "fast"
        else:
            scope_norm = "all"
        to_cancel: list[threading.Event] = []
        protected_external = 0
        with self._lock:
            self.bg_preempt.set()
            to_cancel.extend(self._bg_cancels)
            if scope_norm == "fast":
                to_cancel.extend(self._fast_cancels)
                protected_external = len(self._external_cancels)
                if protected_external:
                    self._stats["external_protected_interrupts"] += 1
            elif scope_norm == "all":
                to_cancel.extend(self._fast_cancels)
                to_cancel.extend(self._external_cancels)
            self._stats["interrupts"] += 1
            self._stats["interrupt_cancelled_reqs"] += len(to_cancel)
        for ev in to_cancel:
            ev.set()
        if not self.has_interactive():
            # Allow subsequent speculative prefills after a brief settle window.
            self.bg_preempt.clear()
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        return {
            "ok": True,
            "scope": scope_norm,
            "reason": str(reason or "api")[:64],
            "cancelled": len(to_cancel),
            "protected_external": protected_external,
            "elapsed_ms": elapsed_ms,
        }

    @contextmanager
    def admit(self, opts: DuplexOptions, cancel: threading.Event):
        """Register request tenant & priority and preempt only lower/same-tenant work."""
        preempted_bg = 0
        preempted_fast = 0
        protected_external = 0
        with self._lock:
            if opts.priority == "interrupt":
                self.bg_preempt.set()
                bg_list = [e for e in self._bg_cancels if e is not cancel]
                fast_list = [e for e in self._fast_cancels if e is not cancel]
                preempted_bg = len(bg_list)
                preempted_fast = len(fast_list)
                protected_external = len(self._external_cancels)
                self._stats["interrupts"] += 1
                self._stats["interrupt_cancelled_reqs"] += preempted_bg + preempted_fast
                if preempted_bg:
                    self._stats["bg_preempted"] += preempted_bg
                if protected_external:
                    self._stats["external_protected_interrupts"] += 1
                if opts.tenant == "external":
                    self._external_cancels.add(cancel)
                else:
                    self._fast_cancels.add(cancel)
            elif opts.priority == "interactive":
                self.bg_preempt.set()
                bg_list = [e for e in self._bg_cancels if e is not cancel]
                fast_list = []
                preempted_bg = len(bg_list)
                if preempted_bg:
                    self._stats["bg_preempted"] += preempted_bg
                if opts.tenant == "fast":
                    self._fast_cancels.add(cancel)
                else:
                    self._external_cancels.add(cancel)
            else:
                bg_list = []
                fast_list = []
                self._bg_cancels.add(cancel)
        for ev in bg_list:
            ev.set()
        for ev in fast_list:
            ev.set()
        meta = {
            "priority": opts.priority,
            "tenant": opts.tenant,
            "slot_key": opts.slot_key,
            "preempted_bg": preempted_bg,
            "preempted_fast": preempted_fast,
            "preempted_interactive": preempted_fast,
            "protected_external": protected_external,
        }
        prev_q_prio = None
        if self._fifo_lock is not None:
            prev_q_prio = self._fifo_lock.set_thread_priority(self.queue_priority_for(opts))
        try:
            yield meta
        finally:
            if self._fifo_lock is not None and prev_q_prio is not None:
                self._fifo_lock.set_thread_priority(prev_q_prio)
            with self._lock:
                self._bg_cancels.discard(cancel)
                self._fast_cancels.discard(cancel)
                self._external_cancels.discard(cancel)
                if not self._fast_cancels and not self._external_cancels:
                    self.bg_preempt.clear()

    def record_slot_usage(
        self,
        opts: DuplexOptions,
        prompt_tokens: int,
        cached_tokens: int,
    ) -> dict[str, Any]:
        evicted = False
        pinned = False
        with self._lock:
            key = opts.slot_key
            if key and (opts.kv_pin or key in self._pinned_slots):
                pinned = True
                entry = self._pinned_slots.get(key)
                if entry is None:
                    self._pinned_slots[key] = {
                        "prompt_tokens": prompt_tokens,
                        "cached_tokens": cached_tokens,
                        "hits": 1 if cached_tokens > 0 else 0,
                        "evictions": 0,
                        "updated_at": round(time.time(), 3),
                    }
                else:
                    was_warm = entry.get("prompt_tokens", 0) >= 64
                    if cached_tokens > 0:
                        entry["hits"] = entry.get("hits", 0) + 1
                        self._stats["pinned_hits"] += 1
                    elif was_warm and prompt_tokens >= 64:
                        evicted = True
                        entry["evictions"] = entry.get("evictions", 0) + 1
                        self._stats["pinned_evictions"] += 1
                    entry["prompt_tokens"] = prompt_tokens
                    entry["cached_tokens"] = cached_tokens
                    entry["updated_at"] = round(time.time(), 3)
        return {
            "pinned": pinned,
            "evicted": evicted,
            "slot_key": opts.slot_key,
        }

    def note_bg_skipped(self) -> None:
        with self._lock:
            self._stats["bg_skipped_busy"] += 1

    def note_bg_preempted(self) -> None:
        with self._lock:
            self._stats["bg_preempted"] += 1

    def note_prefill_done(self, priority: str) -> None:
        with self._lock:
            if priority == "background":
                self._stats["bg_prefills"] += 1
            else:
                self._stats["interactive_prefills"] += 1

    def note_vision_preencode(self) -> None:
        with self._lock:
            self._stats["vision_preencodes"] += 1

    def capabilities_payload(self, *, vision_preencode: bool = False) -> dict[str, Any]:
        with self._lock:
            feats = list(self.FEATURES)
            if vision_preencode and "vision_preencode" not in feats:
                feats.append("vision_preencode")
            stats = dict(self._stats)
            if self._fifo_lock is not None:
                stats["priority_fastlane_jumps"] = int(self._fifo_lock.fastlane_jumps)
            return {
                "codesign_version": self.CODESIGN_VERSION,
                "features": feats,
                "pinned_slots": sorted(self._pinned_slots.keys()),
                "active": {
                    "fast": len(self._fast_cancels),
                    "external": len(self._external_cancels),
                    "background": len(self._bg_cancels),
                    "interactive": len(self._fast_cancels) + len(self._external_cancels),
                },
                "stats": stats,
                "slots": {k: dict(v) for k, v in self._pinned_slots.items()},
            }


def run_duplex_prefill(
    svc: Any,
    ids: Any,
    opts: DuplexOptions,
    cancel: threading.Event,
) -> dict[str, Any]:
    """Execute zero-decode `prefill_only` on a prepared `kvmem.Prompt`.

    For `background` priority, never blocks an interactive turn: returns
    `skipped_busy` immediately if the engine lock is held, and aborts via
    `CombinedEvent(cancel, svc.duplex.bg_preempt)` if an interactive turn
    arrives mid-prefill.
    """
    t0 = time.perf_counter()
    duplex: DuplexCoordinator = svc.duplex
    is_bg = opts.priority == "background"

    if is_bg and (getattr(svc, "real_requests_pending", 0) > 0 or duplex.has_interactive()):
        duplex.note_bg_skipped()
        return {
            "status": "skipped_busy",
            "priority": opts.priority,
            "slot_key": opts.slot_key,
            "prompt_tokens": len(ids),
            "cached_tokens": 0,
            "prefill_ms": round((time.perf_counter() - t0) * 1000.0, 1),
            "preempted": False,
        }

    bg_preempt_ev = threading.Event() if is_bg else cancel
    with duplex.admit(opts, bg_preempt_ev) as admit_meta:
        acquired = svc.fifo.acquire(blocking=not is_bg)
        if not acquired:
            duplex.note_bg_skipped()
            return {
                "status": "skipped_busy",
                "priority": opts.priority,
                "slot_key": opts.slot_key,
                "prompt_tokens": len(ids),
                "cached_tokens": 0,
                "prefill_ms": round((time.perf_counter() - t0) * 1000.0, 1),
                "preempted": False,
            }
        try:
            if is_bg and (bg_preempt_ev.is_set() or duplex.bg_preempt.is_set() or cancel.is_set()):
                duplex.note_bg_preempted()
                return {
                    "status": "preempted",
                    "priority": opts.priority,
                    "slot_key": opts.slot_key,
                    "prompt_tokens": len(ids),
                    "cached_tokens": 0,
                    "prefill_ms": round((time.perf_counter() - t0) * 1000.0, 1),
                    "preempted": True,
                }
            warm_cancel = (
                CombinedEvent(cancel, bg_preempt_ev, duplex.bg_preempt, getattr(svc, "pin_preempt", None))
                if is_bg
                else cancel
            )
            gen = svc.engine.generate(ids, 0, {}, warm_cancel, prefill_only=True)
            try:
                for _ in gen:
                    if warm_cancel.is_set():
                        break
            finally:
                gen.close()

            elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 1)
            if is_bg and (bg_preempt_ev.is_set() or duplex.bg_preempt.is_set()) and not cancel.is_set():
                duplex.note_bg_preempted()
                return {
                    "status": "preempted",
                    "priority": opts.priority,
                    "slot_key": opts.slot_key,
                    "prompt_tokens": len(ids),
                    "cached_tokens": 0,
                    "prefill_ms": elapsed_ms,
                    "preempted": True,
                }

            last = dict(getattr(svc.engine, "last", None) or {})
            reused = int(last.get("reused") or 0)
            prompt_ms = float(last.get("prompt_ms") or elapsed_ms)
            duplex.note_prefill_done(opts.priority)
            slot_info = duplex.record_slot_usage(opts, len(ids), reused)
            return {
                "status": "prefilled",
                "priority": opts.priority,
                "slot_key": opts.slot_key,
                "prompt_tokens": len(ids),
                "cached_tokens": reused,
                "prefill_ms": round(prompt_ms, 1),
                "preempted": False,
                "preempted_bg": admit_meta["preempted_bg"],
                "preempted_interactive": admit_meta["preempted_interactive"],
                **slot_info,
            }
        finally:
            svc.fifo.release()


def run_vision_preencode(
    svc: Any,
    image_url: str,
    cancel: threading.Event | None = None,
) -> dict[str, Any]:
    """Speculatively encode an image into VisionShm during SpeechStart.

    When the vision encoder runs on CPU (`cpu_only` or `on_cpu`), this executes
    without acquiring `svc.fifo` so image encoding overlaps with GPU text work.
    On GPU-resident vision encoders, it acquires `svc.fifo` non-blockingly and
    yields immediately if an interactive turn is active or waiting.
    """
    v = getattr(svc, "vision", None)
    if v is None or not isinstance(image_url, str) or not image_url.strip():
        return {"ok": False, "error": "vision unavailable or empty image_url"}
    t0 = time.perf_counter()
    duplex: DuplexCoordinator = svc.duplex
    on_cpu = bool(getattr(v, "cpu_only", False) or getattr(v, "on_cpu", False))
    vision_up = getattr(svc, "_vision_up", None)
    with duplex._vision_lock:
        if on_cpu:
            if callable(vision_up):
                vision_up()
            res = v.encode(image_url)
            if hasattr(svc, "last_image_at"):
                svc.last_image_at = time.time()
        else:
            if (
                duplex.bg_preempt.is_set()
                or duplex.has_interactive()
                or (cancel is not None and cancel.is_set())
            ):
                return {"ok": True, "preempted": True, "elapsed_ms": 0.0, "on_cpu": False}
            if not svc.fifo.acquire(blocking=False):
                return {"ok": True, "preempted": True, "elapsed_ms": 0.0, "on_cpu": False}
            try:
                if callable(vision_up):
                    vision_up()
                res = v.encode(image_url)
                if hasattr(svc, "last_image_at"):
                    svc.last_image_at = time.time()
            finally:
                svc.fifo.release()
    duplex.note_vision_preencode()
    elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 1)
    n_tok = int(res[1]) if isinstance(res, tuple) and len(res) >= 2 else 0
    return {
        "ok": True,
        "preempted": False,
        "tokens": n_tok,
        "elapsed_ms": elapsed_ms,
        "on_cpu": on_cpu,
    }
