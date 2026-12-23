#!/usr/bin/env python3
"""Apply or revert KV-Dive x KVMem full-duplex co-design hooks on a PolyStrata tree.

Usage:
    python3 integrations/kvmem/apply_to_polystrata.py /path/to/polystrata
    python3 integrations/kvmem/apply_to_polystrata.py --revert /path/to/polystrata
"""
from __future__ import annotations

import argparse
from pathlib import Path
import re
import shutil
import sys


MARKER_BEGIN = "# BEGIN KVDIVE_CODESIGN"
MARKER_END = "# END KVDIVE_CODESIGN"

HOOKS = [
    (
        "INIT",
        "        self.real_requests_pending = 0\n",
        """        self.real_requests_pending = 0
        # BEGIN KVDIVE_CODESIGN_INIT
        from serve.codesign import DuplexCoordinator, PriorityFifoLock
        self.fifo = PriorityFifoLock()
        self.duplex = DuplexCoordinator()
        self.duplex.attach_fifo_lock(self.fifo)
        # END KVDIVE_CODESIGN_INIT
""",
    ),
    (
        "GET",
        '            if path == "/metrics":\n',
        """            # BEGIN KVDIVE_CODESIGN_GET
            if path == "/v1/kv/capabilities":
                if self._authorized():
                    has_vis = getattr(svc, "vision", None) is not None
                    self._json(200, svc.duplex.capabilities_payload(vision_preencode=has_vis))
                return
            # END KVDIVE_CODESIGN_GET
            if path == "/metrics":
""",
    ),
    (
        "POST",
        '            if path == "/unload":                            # give the GPU back now (between requests)\n',
        """            # BEGIN KVDIVE_CODESIGN_POST
            if path == "/v1/kv/interrupt":
                if self._authorized():
                    raw_body = self._body()
                    body_obj = json.loads(raw_body or b"{}") if raw_body else {}
                    scope = body_obj.get("scope", "all") if isinstance(body_obj, dict) else "all"
                    reason = body_obj.get("reason", "api") if isinstance(body_obj, dict) else "api"
                    self._json(200, svc.duplex.interrupt(scope=scope, reason=reason))
                return
            if path == "/v1/vision/preencode":
                if self._authorized():
                    from serve.codesign import run_vision_preencode
                    raw_body = self._body()
                    body_obj = json.loads(raw_body or b"{}") if raw_body else {}
                    img = body_obj.get("image_url", "") if isinstance(body_obj, dict) else ""
                    res = run_vision_preencode(svc, img)
                    self._json(200 if res.get("ok") else 400, res)
                return
            # END KVDIVE_CODESIGN_POST
            if path == "/unload":                            # give the GPU back now (between requests)
""",
    ),
    (
        "OPENAI_PARSE",
        "            pin_spec = parse_strata_pin(req)\n",
        """            pin_spec = parse_strata_pin(req)
            # BEGIN KVDIVE_CODESIGN_PARSE
            from serve.codesign import apply_header_cache_key, run_duplex_prefill
            apply_header_cache_key(req, getattr(self, "headers", None))
            duplex_opts = svc.duplex.parse_options(req)
            # END KVDIVE_CODESIGN_PARSE
""",
    ),
    (
        "OPENAI_DISPATCH",
        '            if pin_resolved is not None and pin_resolved["prefill_only"]:\n',
        """            # BEGIN KVDIVE_CODESIGN_PREFILL
            if duplex_opts.prefill_only:
                dp_info = run_duplex_prefill(svc, ids, duplex_opts, cancel)
                cid = "chatcmpl-" + uuid.uuid4().hex[:24]
                created = int(time.time())
                model = svc.model_for(req)
                usage = {
                    "prompt_tokens": dp_info["prompt_tokens"],
                    "completion_tokens": 0,
                    "total_tokens": dp_info["prompt_tokens"],
                    "prompt_tokens_details": {"cached_tokens": dp_info["cached_tokens"]},
                }
                if not req.get("stream"):
                    return self._json(200, {
                        "id": cid,
                        "object": "chat.completion",
                        "created": created,
                        "model": model,
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "stop"}],
                        "usage": usage,
                        "kv_duplex": dp_info,
                    })
                self._sse()
                c1 = {"id": cid, "object": "chat.completion.chunk", "created": created, "model": model,
                      "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": None}]}
                c2 = {"id": cid, "object": "chat.completion.chunk", "created": created, "model": model,
                      "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                      "usage": usage, "kv_duplex": dp_info}
                self._sse_write(f"data: {json.dumps(c1, separators=(',', ':'))}\\n\\n".encode())
                self._sse_write(f"data: {json.dumps(c2, separators=(',', ':'))}\\n\\n".encode())
                self._sse_write(b"data: [DONE]\\n\\n")
                return
            # END KVDIVE_CODESIGN_PREFILL
            if pin_resolved is not None and pin_resolved["prefill_only"]:
""",
    ),
    (
        "OPENAI_ADMIT",
        "                base_chunks = openai_chunks(svc, req, ids, thinking, active_tools, max_new, cancel, run=run, force=force,\n                                            suppress_tools=no_tools)\n",
        """                base_chunks = openai_chunks(svc, req, ids, thinking, active_tools, max_new, cancel, run=run, force=force,
                                            suppress_tools=no_tools)
                # BEGIN KVDIVE_CODESIGN_ADMIT
                def with_duplex(src, _opts=duplex_opts, _cancel=cancel):
                    with svc.duplex.admit(_opts, _cancel) as admit_meta:
                        for c in src:
                            if isinstance(c, dict) and c.get("usage") is not None:
                                u = c["usage"]
                                pt = int(u.get("prompt_tokens") or 0)
                                ct = int((u.get("prompt_tokens_details") or {}).get("cached_tokens") or 0)
                                slot_info = svc.duplex.record_slot_usage(_opts, pt, ct)
                                if _opts.explicit or slot_info["pinned"]:
                                    c = {**c, "kv_duplex": {**admit_meta, **slot_info}}
                            yield c
                base_chunks = with_duplex(base_chunks)
                # END KVDIVE_CODESIGN_ADMIT
""",
    ),
]


def strip_hooks(text: str) -> str:
    pattern = re.compile(
        r"^[ \t]*# BEGIN KVDIVE_CODESIGN_[A-Z_]+\n.*?^[ \t]*# END KVDIVE_CODESIGN_[A-Z_]+\n",
        re.MULTILINE | re.DOTALL,
    )
    return pattern.sub("", text)


def resolve_serve_dir(poly_root: Path) -> Path:
    """Locate PolyStrata's `serve/` directory across source (`terminal/serve`) and packaged (`serve`) layouts."""
    for cand in (poly_root / "terminal" / "serve", poly_root / "serve"):
        if (cand / "server.py").is_file():
            return cand
    raise SystemExit(
        f"server.py not found under {poly_root / 'terminal' / 'serve'} or {poly_root / 'serve'}"
    )


def apply_patch(poly_root: Path, revert: bool = False) -> None:
    serve_dir = resolve_serve_dir(poly_root)
    server_py = serve_dir / "server.py"

    src_codesign = Path(__file__).resolve().parent / "codesign.py"
    dst_codesign = serve_dir / "codesign.py"

    raw = server_py.read_text(encoding="utf-8")
    cleaned = strip_hooks(raw)

    if revert:
        server_py.write_text(cleaned, encoding="utf-8")
        if dst_codesign.exists():
            dst_codesign.unlink()
        print(f"Reverted KV-Dive co-design hooks from {poly_root}")
        return

    shutil.copy2(src_codesign, dst_codesign)
    updated = cleaned
    for name, anchor, replacement in HOOKS:
        count = updated.count(anchor)
        if count != 1:
            raise SystemExit(f"Hook {name}: expected 1 anchor match in server.py, found {count}")
        updated = updated.replace(anchor, replacement, 1)

    server_py.write_text(updated, encoding="utf-8")
    print(f"Applied {len(HOOKS)} KV-Dive co-design hooks + codesign.py into {poly_root}")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("polystrata_root", type=Path)
    ap.add_argument("--revert", action="store_true")
    args = ap.parse_args()
    apply_patch(args.polystrata_root.resolve(), revert=args.revert)


if __name__ == "__main__":
    main()
