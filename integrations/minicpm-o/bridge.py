#!/usr/bin/env python3
"""OpenAI-compatible serving bridge for MiniCPM-o 5.5 (`OpenBMB/llama.cpp-omni`).

Pure Python 3.9+ standard library (zero third-party dependencies). Adapts a
`llama-omni-server` instance (`ws://127.0.0.1:18080/backend`) into a standard
OpenAI-compatible HTTP endpoint (`http://127.0.0.1:18088`) consumed directly by
stock `kv-dive` (`DIVE_API_MODE=openai_compatible`).

Capabilities:
  1. Zero-patch multimodal `turn_based` WebSocket routing:
     -Forwards desktop screenshots (`image_url`) to MiniCPM-o 5.5's native vision
      encoder (`max_slice_nums`) and voice audio (`input_audio` WAV/PCM for
      `DIVE_ASR_BACKEND=omni-chat`) to MiniCPM-o 5.5's native Whisper audio encoder.
     -Streams MiniCPM-o 5.5's native 24 kHz Token2Wav speech as OpenAI SSE
      `choices[0].delta.audio.data` (24 kHz mono 16-bit streaming WAV) whenever
      `modalities` includes `"audio"` (`DIVE_OMNI_OUTPUT=text+audio`), while keeping
      internal routing, JSON, and tool steps strictly text-only.
     -Folds long UIA/DOM observation prompts (>1,100 chars) into `system_prompt`
      on non-TTS turns so unmodified stock `llama-omni-server` never truncates
      observations at its 1,200-char user-turn cap.
  2. Optional shared-weight LCP KV-cache fast path:
     -Automatically detects and uses `POST /v1/chat/completions` when
      `apply_to_llama_omni.py` is applied to `llama.cpp-omni`, transparently
      bootstrapping the shared model over `/backend` on cold-start HTTP 503.
  3. MiniCPM-o 5.5 output & tool-call normalization:
     -Strips `<think>...</think>` reasoning blocks (including truncated blocks).
     -Translates OpenAI `tools` <-> MiniCPM-o 5.5 `<tool_call>` blocks across both
      JSON (`<tool_call>{"name":...}</tool_call>`) and XML
      (`<tool_call><list_windows/></tool_call>`) dialects.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import http.server
import io
import json
import os
import re
import secrets
import socket
import ssl
import struct
import threading
import time
from typing import Any
from urllib.parse import urlsplit
import wave


WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
THINK_CLOSED_RE = re.compile(r"<think>[\s\S]*?</think>", re.IGNORECASE)
THINK_UNCLOSED_RE = re.compile(r"<think>[\s\S]*$", re.IGNORECASE)
TOOL_CALL_RE = re.compile(r"<tool_call>\s*([\s\S]*?)\s*(?:</tool_call>|$)", re.IGNORECASE)
XML_OUTER_RE = re.compile(r"^<([a-zA-Z0-9_.-]+)(?:\s[^>]*)?\s*(?:/>|>([\s\S]*?)</\1>)\s*$")
XML_ARG_RE = re.compile(r"<([a-zA-Z0-9_.-]+)>\s*([\s\S]*?)\s*</\1>")


class MinimalWSClient:
    """Pure-stdlib RFC 6455 WebSocket client."""

    def __init__(self, url: str, timeout: float = 120.0) -> None:
        self.url = url
        self.timeout = timeout
        self._sock: socket.socket | None = None
        self._buf = bytearray()
        self._closed = False

    def connect(self) -> None:
        parsed = urlsplit(self.url)
        scheme = parsed.scheme.lower()
        if scheme not in ("ws", "wss"):
            raise ValueError(f"Unsupported WebSocket scheme: {scheme}")
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or (443 if scheme == "wss" else 80)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"

        raw_sock = socket.create_connection((host, port), timeout=self.timeout)
        raw_sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if scheme == "wss":
            ctx = ssl.create_default_context()
            raw_sock = ctx.wrap_socket(raw_sock, server_hostname=host)
        raw_sock.settimeout(self.timeout)
        self._sock = raw_sock
        self._closed = False

        ws_key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        expected_accept = base64.b64encode(
            hashlib.sha1((ws_key + WS_GUID).encode("ascii")).digest()
        ).decode("ascii")

        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {ws_key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self._sock.sendall(req.encode("utf-8"))

        hdr_buf = bytearray()
        while b"\r\n\r\n" not in hdr_buf:
            chunk = self._sock.recv(4096)
            if not chunk:
                raise ConnectionError("WebSocket closed during HTTP upgrade")
            hdr_buf.extend(chunk)
            if len(hdr_buf) > 65536:
                raise ConnectionError("WebSocket upgrade headers too large")
        sep = hdr_buf.index(b"\r\n\r\n")
        header_bytes = bytes(hdr_buf[:sep])
        self._buf = bytearray(hdr_buf[sep + 4 :])

        lines = header_bytes.decode("iso-8859-1").split("\r\n")
        if not lines or "101" not in lines[0]:
            raise ConnectionError(f"WebSocket handshake rejected: {lines[0] if lines else 'empty'}")
        headers: dict[str, str] = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if headers.get("sec-websocket-accept") != expected_accept:
            raise ConnectionError("WebSocket Sec-WebSocket-Accept mismatch")

    def _recv_exact(self, n: int) -> bytes:
        assert self._sock is not None
        while len(self._buf) < n:
            chunk = self._sock.recv(max(4096, n - len(self._buf)))
            if not chunk:
                raise ConnectionError("WebSocket closed unexpectedly")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def send_frame(self, opcode: int, payload: bytes) -> None:
        if self._closed or self._sock is None:
            raise ConnectionError("WebSocket already closed")
        mask = secrets.token_bytes(4)
        length = len(payload)
        header = bytearray([0x80 | (opcode & 0x0F)])
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self._sock.sendall(bytes(header) + masked)

    def send_json(self, obj: dict[str, Any]) -> None:
        self.send_frame(0x1, json.dumps(obj, ensure_ascii=False).encode("utf-8"))

    def recv_json(self) -> dict[str, Any] | None:
        msg_chunks: list[bytes] = []
        while True:
            head = self._recv_exact(2)
            fin = bool(head[0] & 0x80)
            opcode = head[0] & 0x0F
            masked = bool(head[1] & 0x80)
            length = head[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            mask = self._recv_exact(4) if masked else b""
            payload = self._recv_exact(length) if length else b""
            if masked:
                payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
            if opcode == 0x8:
                self.close()
                return None
            if opcode == 0x9:
                self.send_frame(0xA, payload)
                continue
            if opcode == 0xA:
                continue
            if opcode in (0x0, 0x1, 0x2):
                msg_chunks.append(payload)
                if fin:
                    raw = b"".join(msg_chunks).decode("utf-8", errors="replace")
                    return json.loads(raw)

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        if self._sock is not None:
            try:
                mask = b"\x00\x00\x00\x00"
                self._sock.sendall(b"\x88\x80" + mask)
            except OSError:
                pass
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None


def strip_data_uri(raw: str) -> str:
    s = raw.strip()
    if s.startswith("data:") and ";base64," in s:
        return s.split(";base64,", 1)[1].strip()
    return s


def strip_think_blocks(text: str) -> str:
    cleaned = THINK_CLOSED_RE.sub("", text or "")
    cleaned = THINK_UNCLOSED_RE.sub("", cleaned)
    return cleaned.strip()


def format_tools_prompt(tools: list[dict[str, Any]] | None) -> str:
    if not tools or not isinstance(tools, list):
        return ""
    lines = [
        "# Available Tools",
        "When you need to call a tool, output ONLY valid JSON wrapped in <tool_call> tags:",
        '<tool_call>{"name": "TOOL_NAME", "arguments": {"arg": "value"}}</tool_call>',
        "Tools:",
    ]
    count = 0
    for item in tools:
        if not isinstance(item, dict):
            continue
        fn = item.get("function") if isinstance(item.get("function"), dict) else item
        name = str(fn.get("name") or "").strip()
        if not name:
            continue
        desc = str(fn.get("description") or "").strip().splitlines()[0] if fn.get("description") else ""
        params = fn.get("parameters") if isinstance(fn.get("parameters"), dict) else {}
        props = params.get("properties") if isinstance(params.get("properties"), dict) else {}
        req_set = set(params.get("required") or [])
        arg_parts: list[str] = []
        for k, spec in props.items():
            ty = spec.get("type", "any") if isinstance(spec, dict) else "any"
            mark = "*" if k in req_set else ""
            arg_parts.append(f"{k}{mark}:{ty}")
        sig = f"- {name}({', '.join(arg_parts)})"
        if desc:
            sig += f": {desc[:140]}"
        lines.append(sig)
        count += 1
    return "\n".join(lines) if count > 0 else ""


def _coerce_scalar(raw: str) -> Any:
    val = raw.strip()
    if not val:
        return ""
    try:
        return json.loads(val)
    except Exception:
        return val


def parse_minicpm_tool_calls(text: str) -> tuple[str, list[dict[str, Any]]]:
    """Extract JSON or XML `<tool_call>...</tool_call>` blocks into OpenAI tool_calls."""
    if "<tool_call>" not in text.lower():
        return text.strip(), []

    calls: list[dict[str, Any]] = []
    ts_ms = int(time.time() * 1000)
    for match in TOOL_CALL_RE.finditer(text):
        body = match.group(1).strip()
        if not body:
            continue
        name: str | None = None
        args: dict[str, Any] = {}
        if body.startswith("{"):
            try:
                obj = json.loads(body)
                if isinstance(obj, dict) and obj.get("name"):
                    name = str(obj["name"]).strip()
                    raw_args = obj.get("arguments", {})
                    if isinstance(raw_args, str):
                        parsed_args = json.loads(raw_args) if raw_args.strip() else {}
                        args = parsed_args if isinstance(parsed_args, dict) else {"value": parsed_args}
                    elif isinstance(raw_args, dict):
                        args = raw_args
            except Exception:
                name = None
        if not name:
            xm = XML_OUTER_RE.match(body)
            if xm:
                name = xm.group(1).strip()
                inner = (xm.group(2) or "").strip()
                if inner.startswith("{"):
                    try:
                        parsed_inner = json.loads(inner)
                        if isinstance(parsed_inner, dict):
                            args = parsed_inner
                    except Exception:
                        pass
                elif inner:
                    for am in XML_ARG_RE.finditer(inner):
                        args[am.group(1).strip()] = _coerce_scalar(am.group(2))
        if name:
            idx = len(calls)
            calls.append(
                {
                    "index": idx,
                    "id": f"call_{ts_ms}_{idx}",
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": json.dumps(args, ensure_ascii=False, separators=(",", ":")),
                    },
                }
            )

    if not calls:
        return text.strip(), []
    prose = TOOL_CALL_RE.sub("", text).strip()
    return prose, calls


def input_audio_b64_to_omni_f32_16k_b64(raw_b64: str) -> str:
    """Convert OpenAI `input_audio.data` (WAV or 16kHz s16le PCM) to 16kHz mono float32 base64."""
    raw = base64.b64decode(strip_data_uri(raw_b64))
    if not raw:
        return ""

    samples_f32: list[float] = []
    src_rate = 16000
    if raw[:4] == b"RIFF" and raw[8:12] == b"WAVE":
        with wave.open(io.BytesIO(raw), "rb") as wf:
            channels = max(1, wf.getnchannels())
            sampwidth = wf.getsampwidth()
            src_rate = max(1, wf.getframerate())
            frames = wf.readframes(wf.getnframes())
        if sampwidth == 2:
            count = len(frames) // 2
            ints = struct.unpack(f"<{count}h", frames[: count * 2])
            for i in range(0, len(ints), channels):
                mono = sum(ints[i : i + channels]) / (channels * 32768.0)
                samples_f32.append(max(-1.0, min(1.0, mono)))
        elif sampwidth == 1:
            for i in range(0, len(frames), channels):
                mono = (sum(frames[i : i + channels]) / channels - 128.0) / 128.0
                samples_f32.append(max(-1.0, min(1.0, mono)))
        elif sampwidth == 4:
            count = len(frames) // 4
            ints32 = struct.unpack(f"<{count}i", frames[: count * 4])
            for i in range(0, len(ints32), channels):
                mono = sum(ints32[i : i + channels]) / (channels * 2147483648.0)
                samples_f32.append(max(-1.0, min(1.0, mono)))
    else:
        count = len(raw) // 2
        ints = struct.unpack(f"<{count}h", raw[: count * 2])
        samples_f32 = [max(-1.0, min(1.0, s / 32768.0)) for s in ints]

    if not samples_f32:
        return ""
    if src_rate != 16000 and len(samples_f32) > 1:
        dst_len = max(1, int(round(len(samples_f32) * 16000.0 / src_rate)))
        ratio = (len(samples_f32) - 1) / max(1, dst_len - 1)
        resampled: list[float] = []
        for idx in range(dst_len):
            pos = idx * ratio
            lo = int(pos)
            hi = min(len(samples_f32) - 1, lo + 1)
            frac = pos - lo
            resampled.append(samples_f32[lo] * (1.0 - frac) + samples_f32[hi] * frac)
        samples_f32 = resampled

    packed = struct.pack(f"<{len(samples_f32)}f", *samples_f32)
    return base64.b64encode(packed).decode("ascii")


def build_streaming_wav_header(sample_rate: int = 24000, channels: int = 1, bits: int = 16) -> bytes:
    """Build a 44-byte RIFF/WAVE header with streaming 0x7FFFFFFF data length."""
    byte_rate = sample_rate * channels * (bits // 8)
    block_align = channels * (bits // 8)
    data_size = 0x7FFFFFFF - 36
    return struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF",
        data_size + 36,
        b"WAVE",
        b"fmt ",
        16,
        1,  # PCM
        channels,
        sample_rate,
        byte_rate,
        block_align,
        bits,
        b"data",
        data_size,
    )


def omni_f32_24k_b64_to_pcm16_bytes(b64: str, prepend_wav_header: bool) -> bytes:
    """Convert MiniCPM-o 5.5 24 kHz Float32 Base64 audio into 24 kHz s16le (with optional WAV header)."""
    raw = base64.b64decode(b64.strip())
    n = len(raw) // 4
    if n <= 0:
        return b""
    floats = struct.unpack(f"<{n}f", raw[: n * 4])
    s16 = [
        int(round(max(-1.0, min(1.0, v if v == v else 0.0)) * 32767.0))
        for v in floats
    ]
    pcm = struct.pack(f"<{n}h", *s16)
    return (build_streaming_wav_header(24000, 1, 16) + pcm) if prepend_wav_header else pcm


def prepare_request_messages(
    messages: list[dict[str, Any]],
    tools: list[dict[str, Any]] | None,
) -> tuple[list[dict[str, str]], list[dict[str, Any]], bool, bool]:
    """Normalize OpenAI messages into:
      1) `flat_messages` for shared-weight text `/v1/chat/completions`,
      2) `ws_messages` for `llama-omni-server` `turn_based` WebSocket `/backend`
         (folding long >1,100-char user/tool text into `system` so stock
         `ws_handler.cpp` never truncates UIA/DOM trees at 1,200 chars),
      3) `(has_image, has_audio)` flags.
    """
    tools_hint = format_tools_prompt(tools)
    flat: list[dict[str, str]] = []
    system_chunks: list[str] = []
    non_system: list[dict[str, Any]] = []
    has_image = False
    has_audio = False

    for raw_msg in messages or []:
        if not isinstance(raw_msg, dict):
            continue
        role = str(raw_msg.get("role") or "user").strip()
        content = raw_msg.get("content")
        text_parts: list[str] = []
        media_parts: list[dict[str, Any]] = []

        if isinstance(content, str):
            if content:
                text_parts.append(content)
        elif isinstance(content, list):
            for part in content:
                if isinstance(part, str):
                    text_parts.append(part)
                elif isinstance(part, dict):
                    ptype = str(part.get("type") or "")
                    if ptype == "text":
                        txt = str(part.get("text") or "")
                        if txt:
                            text_parts.append(txt)
                    elif ptype == "image_url":
                        iu = part.get("image_url")
                        url = iu.get("url", "") if isinstance(iu, dict) else str(iu or "")
                        if url:
                            has_image = True
                            media_parts.append({"type": "image_url", "image_url": {"url": url}})
                    elif ptype == "input_audio":
                        ia = part.get("input_audio")
                        data = ia.get("data", "") if isinstance(ia, dict) else ""
                        if data:
                            f32_b64 = input_audio_b64_to_omni_f32_16k_b64(str(data))
                            if f32_b64:
                                has_audio = True
                                media_parts.append({"type": "audio", "data": f32_b64})

        joined = "\n".join(p for p in text_parts if p)
        if role == "assistant" and isinstance(raw_msg.get("tool_calls"), list):
            tc_lines: list[str] = []
            for tc in raw_msg["tool_calls"]:
                fn = tc.get("function") if isinstance(tc, dict) else None
                if isinstance(fn, dict) and fn.get("name"):
                    raw_args = fn.get("arguments", "{}")
                    try:
                        args_obj = json.loads(raw_args) if isinstance(raw_args, str) else raw_args
                    except Exception:
                        args_obj = {}
                    tc_lines.append(
                        "<tool_call>"
                        + json.dumps({"name": fn["name"], "arguments": args_obj}, ensure_ascii=False)
                        + "</tool_call>"
                    )
            if tc_lines:
                joined = (joined + "\n" if joined else "") + "\n".join(tc_lines)
        elif role == "tool":
            role = "user"
            joined = f"<tool_response>\n{joined}\n</tool_response>"

        if role == "system":
            if joined.strip():
                system_chunks.append(joined.strip())
            flat.append({"role": "system", "content": joined})
        else:
            flat.append({"role": role, "content": joined})
            non_system.append({"role": role, "text": joined, "media": media_parts})

    if tools_hint:
        system_chunks.append(tools_hint)
        if flat and flat[0]["role"] == "system":
            flat[0]["content"] = flat[0]["content"] + "\n\n" + tools_hint
        else:
            flat.insert(0, {"role": "system", "content": tools_hint})

    # Guard the shared-weight `/v1/chat/completions` context window (12,288 tokens on
    # `llama-omni-server`, max_prompt ~11,232). If total tokens exceed `max_prompt`,
    # upstream truncates from token 0 — wiping the system prompt and dropping KV cache
    # reuse from ~96% to 0% (~40s cold prefills). Preserve the leading `system` message
    # byte-for-byte so `ChatCache::systems` still restores in ~26 ms, and trim only
    # the oldest middle conversation turns when approaching the limit.
    flat = _trim_flat_messages_preserving_system(flat)

    # Build WS turn_based messages: fold prior history or >1,100-char context into
    # system_prompt so stock ws_handler.cpp's 1,200-char non-system cap never drops tokens.
    ws_messages: list[dict[str, Any]] = []
    if not non_system:
        non_system.append({"role": "user", "text": "Hello", "media": []})

    prior = non_system[:-1]
    last = non_system[-1]
    if prior:
        hist_lines = ["Recent conversation history:"]
        for item in prior[-10:]:
            r_tag = "Assistant" if item["role"] == "assistant" else "User"
            if item["text"].strip():
                hist_lines.append(f"[{r_tag}]\n{item['text'].strip()}")
        if len(hist_lines) > 1:
            system_chunks.append("\n\n".join(hist_lines))

    last_text = str(last["text"] or "").strip()
    last_has_image = any(m.get("type") == "image_url" for m in last["media"])
    last_has_audio = any(m.get("type") == "audio" for m in last["media"])

    if last["media"]:
        # Upstream `llama-omni-server` (`omni.cpp`) evaluates `vision_embed`,
        # `audio_embed`, and `user_text` in an `if / else if / else if` chain,
        # so any user text sent alongside image or audio in `turn_based` mode
        # is silently dropped. Fold the full current-turn text into `system`
        # so the model sees both the instructions/observations and the media.
        if last_text:
            system_chunks.append(
                "Current user request and context (refer to the attached media in the user turn):\n"
                + last_text
            )
        last_text = ""
    else:
        if len(last_text) > 1100:
            overflow_head = last_text[:-900]
            tail_keep = last_text[-900:]
            system_chunks.append(f"Current turn observation context:\n{overflow_head}")
            last_text = f"(Continued from observation context above)\n{tail_keep}"
        if not last_text:
            last_text = "Please respond based on the attached media."

    if system_chunks:
        ws_messages.append({"role": "system", "content": "\n\n".join(system_chunks)})

    if last["media"]:
        content_arr: list[dict[str, Any]] = []
        if last_text:
            content_arr.append({"type": "text", "text": last_text})
        content_arr.extend(last["media"])
        ws_messages.append({"role": "user", "content": content_arr})
    else:
        ws_messages.append({"role": "user", "content": last_text})

    return flat, ws_messages, last_has_image, last_has_audio


def _estimate_tokens(text: str) -> int:
    """Conservative token estimator for mixed CJK + ASCII text."""
    if not text:
        return 0
    ascii_chars = sum(1 for ch in text if ord(ch) < 128)
    non_ascii = len(text) - ascii_chars
    return int(ascii_chars / 3.4 + non_ascii * 1.15) + 8


def _truncate_text_to_token_budget(text: str, budget_tokens: int) -> str:
    """Truncate a single oversized observation keeping head and tail within budget."""
    if budget_tokens <= 64 or _estimate_tokens(text) <= budget_tokens:
        return text
    # Approximate max chars conservatively from ratio of estimated tokens to length.
    est = max(1, _estimate_tokens(text))
    max_chars = max(200, int(len(text) * (budget_tokens / est) * 0.92))
    if len(text) <= max_chars:
        return text
    head_len = int(max_chars * 0.65)
    tail_len = max(80, max_chars - head_len - 48)
    omitted = len(text) - head_len - tail_len
    return f"{text[:head_len]}\n...[{omitted} chars trimmed for context window]...\n{text[-tail_len:]}"


def _trim_flat_messages_preserving_system(
    flat: list[dict[str, str]],
    max_prompt_tokens: int = 10_200,
) -> list[dict[str, str]]:
    """Keep leading system message byte-for-byte and trim oldest middle turns
    (and oversized single observations) before `llama-omni-server`'s 11,232-token
    head-truncation cliff."""
    if not flat:
        return flat
    total = sum(_estimate_tokens(m.get("content", "")) for m in flat)
    if total <= max_prompt_tokens:
        return flat

    has_sys = flat[0].get("role") == "system"
    head = [flat[0]] if has_sys else []
    body = list(flat[1:]) if has_sys else list(flat)
    if not body:
        return flat

    sys_tokens = sum(_estimate_tokens(m.get("content", "")) for m in head)
    avail_for_body = max(600, max_prompt_tokens - sys_tokens - 64)

    # Always keep the opening user goal (body[0]), capping only if huge.
    first_budget = min(avail_for_body // 2, 1600) if len(body) > 1 else avail_for_body
    first_user = {
        "role": body[0].get("role", "user"),
        "content": _truncate_text_to_token_budget(body[0].get("content", ""), first_budget),
    }
    if len(body) == 1:
        return head + [first_user]

    tail_candidates = body[1:]
    remaining = max(400, avail_for_body - _estimate_tokens(first_user["content"]) - 32)

    kept_tail: list[dict[str, str]] = []
    used = 0
    for msg in reversed(tail_candidates):
        content = msg.get("content", "")
        cost = _estimate_tokens(content)
        if not kept_tail and cost > remaining:
            # Always keep the latest message, trimming its oversized body cleanly.
            capped = _truncate_text_to_token_budget(content, remaining)
            kept_tail.append({"role": msg.get("role", "user"), "content": capped})
            used += _estimate_tokens(capped)
            break
        if kept_tail and used + cost > remaining:
            break
        kept_tail.append(msg)
        used += cost
    kept_tail.reverse()

    dropped = len(tail_candidates) - len(kept_tail)
    out = list(head)
    out.append(first_user)
    if dropped > 0:
        out.append(
            {
                "role": "user",
                "content": f"[Earlier {dropped} intermediate step(s) trimmed to preserve system prompt and KV cache.]",
            }
        )
    out.extend(kept_tail)
    return out


class MiniCpmBridge:
    """Thread-safe OpenAI <-> `llama-omni-server` adapter state."""

    def __init__(
        self,
        omni_http_url: str = "http://127.0.0.1:18080",
        omni_ws_url: str = "ws://127.0.0.1:18080/backend",
        default_model: str = "minicpm-o-5.5",
        max_slice_nums: int = 4,
        timeout: float = 180.0,
    ) -> None:
        self.omni_http_url = omni_http_url.rstrip("/")
        self.omni_ws_url = omni_ws_url
        self.default_model = default_model
        self.max_slice_nums = max(1, min(9, int(max_slice_nums)))
        self.timeout = timeout
        self._lock = threading.Lock()
        self._shared_chat_supported: bool | None = None

    def _http_conn(self, timeout: float | None = None) -> tuple[http.client.HTTPConnection, str]:
        parsed = urlsplit(self.omni_http_url)
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or (443 if parsed.scheme == "https" else 80)
        base_path = parsed.path.rstrip("/")
        to = timeout if timeout is not None else self.timeout
        conn: http.client.HTTPConnection
        if parsed.scheme == "https":
            conn = http.client.HTTPSConnection(host, port, timeout=to)
        else:
            conn = http.client.HTTPConnection(host, port, timeout=to)
        return conn, base_path

    def check_health(self) -> tuple[int, dict[str, Any]]:
        conn, base_path = self._http_conn(timeout=3.0)
        try:
            conn.request("GET", f"{base_path}/health")
            resp = conn.getresponse()
            raw = resp.read().decode("utf-8", errors="replace")
            try:
                upstream = json.loads(raw) if raw.strip() else {}
            except Exception:
                upstream = {"raw": raw[:200]}
            return resp.status, {
                "status": "ok" if resp.status == 200 else "degraded",
                "bridge": "minicpm-o",
                "model": self.default_model,
                "shared_chat_fastpath": bool(self._shared_chat_supported),
                "upstream": upstream,
            }
        except Exception as exc:
            return 503, {
                "status": "unavailable",
                "bridge": "minicpm-o",
                "error": str(exc),
            }
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _bootstrap_ws_session_once(self) -> None:
        ws = MinimalWSClient(self.omni_ws_url, timeout=min(self.timeout, 45.0))
        ws.connect()
        try:
            ws.send_json(
                {
                    "type": "session.init",
                    "payload": {
                        "protocol_version": "5",
                        "mode": "turn_based",
                        "input_mode": "omni",
                        "use_tts": False,
                        "fc_duplex": False,
                        "generate_audio": False,
                        "system_prompt": "You are a helpful desktop assistant.",
                    },
                }
            )
            ws.recv_json()
        finally:
            ws.close()

    def _try_shared_http_chat(
        self,
        model: str,
        flat_messages: list[dict[str, str]],
        max_tokens: int,
        temperature: float,
    ) -> dict[str, Any] | None:
        if self._shared_chat_supported is False:
            return None
        body = json.dumps(
            {
                "model": model,
                "messages": flat_messages,
                "max_tokens": max_tokens,
                "temperature": temperature,
                "stream": False,
            },
            ensure_ascii=False,
        ).encode("utf-8")

        for attempt in range(2):
            conn, base_path = self._http_conn()
            try:
                conn.request(
                    "POST",
                    f"{base_path}/v1/chat/completions",
                    body=body,
                    headers={
                        "Content-Type": "application/json",
                        "Content-Length": str(len(body)),
                    },
                )
                resp = conn.getresponse()
                raw = resp.read().decode("utf-8", errors="replace")
            finally:
                try:
                    conn.close()
                except OSError:
                    pass

            if resp.status in (404, 405, 501):
                self._shared_chat_supported = False
                return None
            if resp.status == 503 and "open /backend session first" in raw and attempt == 0:
                self._bootstrap_ws_session_once()
                continue
            if resp.status == 500 and "Failed to create shared llama_context" in raw:
                # Tight-VRAM 16 GB GPUs may not have headroom for a second KV context;
                # fall back seamlessly to turn_based WebSocket /backend (reusing session octx).
                self._shared_chat_supported = False
                return None
            if resp.status != 200:
                raise RuntimeError(f"llama-omni-server HTTP {resp.status}: {raw[:240]}")

            self._shared_chat_supported = True
            data = json.loads(raw)
            choice = (data.get("choices") or [{}])[0]
            raw_content = str((choice.get("message") or {}).get("content") or "")
            return {
                "raw_text": raw_content,
                "audio_chunks": [],
                "usage": data.get("usage") or {},
            }
        return None

    def _run_ws_turn_based(
        self,
        ws_messages: list[dict[str, Any]],
        max_tokens: int,
        want_audio: bool,
        on_audio_wav_chunk: Any | None = None,
    ) -> dict[str, Any]:
        sys_prompt = "You are a helpful multimodal desktop assistant."
        if ws_messages and ws_messages[0].get("role") == "system":
            sys_prompt = str(ws_messages[0].get("content") or sys_prompt)

        ws: MinimalWSClient | None = None
        session_id = ""
        for attempt in range(25):
            cand = MinimalWSClient(self.omni_ws_url, timeout=self.timeout)
            cand.connect()
            cand.send_json(
                {
                    "type": "session.init",
                    "payload": {
                        "protocol_version": "5",
                        "mode": "turn_based",
                        "input_mode": "omni",
                        "use_tts": want_audio,
                        "fc_duplex": False,
                        "generate_audio": want_audio,
                        "system_prompt": sys_prompt,
                    },
                }
            )
            init_ev = cand.recv_json()
            if init_ev and init_ev.get("type") == "session.created":
                ws = cand
                session_id = str(init_ev.get("session_id") or "")
                break
            cand.close()
            if (
                isinstance(init_ev, dict)
                and init_ev.get("reason") == "session_limit_reached"
                and attempt < 24
            ):
                time.sleep(0.15)
                continue
            raise RuntimeError(f"MiniCPM-o WS session.init failed: {init_ev}")
        assert ws is not None
        try:

            ws.send_json(
                {
                    "type": "input.append",
                    "input": {
                        "messages": ws_messages,
                        "streaming": True,
                        "enable_thinking": False,
                        "use_tts_template": want_audio,
                        "tts": {"enabled": want_audio},
                        "generation": {"max_new_tokens": max_tokens},
                        "max_slice_nums": self.max_slice_nums,
                    },
                }
            )

            text_parts: list[str] = []
            audio_wav_chunks: list[bytes] = []
            audio_emitted = False
            n_tokens = 0
            while True:
                ev = ws.recv_json()
                if ev is None:
                    break
                etype = str(ev.get("type") or "")
                if etype == "response.output.delta":
                    kind = str(ev.get("kind") or "")
                    if kind == "text":
                        frag = str(ev.get("text") or "")
                        if frag:
                            text_parts.append(frag)
                    elif kind == "audio" and want_audio:
                        ab64 = str(ev.get("audio") or "")
                        if ab64:
                            wav_part = omni_f32_24k_b64_to_pcm16_bytes(
                                ab64, prepend_wav_header=not audio_emitted
                            )
                            if wav_part:
                                audio_emitted = True
                                audio_wav_chunks.append(wav_part)
                                if on_audio_wav_chunk is not None:
                                    on_audio_wav_chunk(wav_part)
                elif etype == "response.done":
                    full_text = str(ev.get("text") or "")
                    if full_text and not text_parts:
                        text_parts.append(full_text)
                    done_audio = str(ev.get("audio") or "")
                    if want_audio and done_audio and not audio_emitted:
                        wav_part = omni_f32_24k_b64_to_pcm16_bytes(
                            done_audio, prepend_wav_header=True
                        )
                        if wav_part:
                            audio_emitted = True
                            audio_wav_chunks.append(wav_part)
                            if on_audio_wav_chunk is not None:
                                on_audio_wav_chunk(wav_part)
                    metrics = ev.get("metrics") if isinstance(ev.get("metrics"), dict) else {}
                    n_tokens = int(metrics.get("n_tokens") or 0)
                    break
                elif etype in ("error", "session.closed"):
                    raise RuntimeError(f"MiniCPM-o WS session terminated: {ev}")

            return {
                "raw_text": "".join(text_parts),
                "audio_chunks": audio_wav_chunks,
                "usage": {
                    "prompt_tokens": 0,
                    "completion_tokens": max(1, n_tokens) if text_parts else n_tokens,
                    "total_tokens": max(1, n_tokens) if text_parts else n_tokens,
                },
            }
        finally:
            ws.close()
            if session_id:
                self._close_session_best_effort(session_id)

    def _close_session_best_effort(self, session_id: str) -> None:
        conn, base_path = self._http_conn(timeout=2.0)
        try:
            conn.request("POST", f"{base_path}/sessions/{session_id}/close", body=b"{}")
            conn.getresponse().read()
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def complete(
        self,
        payload: dict[str, Any],
        on_audio_wav_chunk: Any | None = None,
    ) -> dict[str, Any]:
        model = str(payload.get("model") or self.default_model)
        max_tokens = max(1, min(int(payload.get("max_tokens") or 512), 1536))
        temperature = float(
            payload.get("temperature") if payload.get("temperature") is not None else 0.2
        )
        modalities = payload.get("modalities")
        want_audio = isinstance(modalities, list) and any(
            str(m).lower() == "audio" for m in modalities
        )
        tools = payload.get("tools") if isinstance(payload.get("tools"), list) else None
        if tools:
            want_audio = False

        flat_msgs, ws_msgs, has_image, has_audio = prepare_request_messages(
            payload.get("messages") or [], tools
        )

        with self._lock:
            result: dict[str, Any] | None = None
            if not has_image and not has_audio and not want_audio:
                result = self._try_shared_http_chat(model, flat_msgs, max_tokens, temperature)
            if result is None:
                result = self._run_ws_turn_based(
                    ws_msgs,
                    max_tokens=max_tokens,
                    want_audio=want_audio,
                    on_audio_wav_chunk=on_audio_wav_chunk,
                )

        cleaned = strip_think_blocks(str(result.get("raw_text") or ""))
        if tools or "<tool_call>" in cleaned.lower():
            content, tool_calls = parse_minicpm_tool_calls(cleaned)
        else:
            content, tool_calls = cleaned, []

        return {
            "model": model,
            "content": content,
            "tool_calls": tool_calls,
            "audio_chunks": result.get("audio_chunks") or [],
            "finish_reason": "tool_calls" if tool_calls else "stop",
            "usage": result.get("usage") or {
                "prompt_tokens": 0,
                "completion_tokens": 1 if (content or tool_calls) else 0,
                "total_tokens": 1 if (content or tool_calls) else 0,
            },
        }


class MiniCpmBridgeServer(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, server_address: tuple[str, int], bridge: MiniCpmBridge) -> None:
        self.bridge = bridge
        super().__init__(server_address, MiniCpmBridgeHandler)


class MiniCpmBridgeHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: Any) -> None:
        if os.environ.get("MINICPM_BRIDGE_VERBOSE") == "1":
            super().log_message(fmt, *args)

    def _send_json(self, status: int, obj: dict[str, Any]) -> None:
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)

    def _write_sse_obj(self, obj: dict[str, Any]) -> None:
        data = f"data: {json.dumps(obj, ensure_ascii=False, separators=(',', ':'))}\n\n".encode(
            "utf-8"
        )
        self.wfile.write(data)
        self.wfile.flush()

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        bridge: MiniCpmBridge = self.server.bridge  # type: ignore[attr-defined]
        if path in ("/health", "/v1/health"):
            code, body = bridge.check_health()
            self._send_json(code, body)
            return
        if path == "/v1/models":
            self._send_json(
                200,
                {
                    "object": "list",
                    "data": [
                        {
                            "id": bridge.default_model,
                            "object": "model",
                            "created": 1735603200,
                            "owned_by": "openbmb",
                        }
                    ],
                },
            )
            return
        self._send_json(404, {"error": {"message": f"Not found: {path}", "type": "not_found"}})

    def do_POST(self) -> None:
        path = self.path.split("?", 1)[0]
        bridge: MiniCpmBridge = self.server.bridge  # type: ignore[attr-defined]
        length = int(self.headers.get("Content-Length") or "0")
        raw = self.rfile.read(length) if length > 0 else b"{}"
        if path != "/v1/chat/completions":
            self._send_json(404, {"error": {"message": f"Not found: {path}", "type": "not_found"}})
            return

        try:
            payload = json.loads(raw.decode("utf-8"))
            if not isinstance(payload, dict):
                raise ValueError("JSON body must be an object")
        except Exception as exc:
            self._send_json(
                400, {"error": {"message": f"Invalid JSON body: {exc}", "type": "invalid_request"}}
            )
            return

        want_stream = bool(payload.get("stream", False))
        cid = f"chatcmpl-minicpm-{secrets.token_hex(8)}"
        created = int(time.time())

        if not want_stream:
            try:
                out = bridge.complete(payload)
            except Exception as exc:
                self._send_json(
                    502, {"error": {"message": str(exc), "type": "upstream_error"}}
                )
                return
            msg: dict[str, Any] = {"role": "assistant", "content": out["content"]}
            if out["tool_calls"]:
                msg["tool_calls"] = out["tool_calls"]
            if out["audio_chunks"]:
                msg["audio"] = {
                    "data": base64.b64encode(b"".join(out["audio_chunks"])).decode("ascii"),
                    "transcript": out["content"],
                }
            self._send_json(
                200,
                {
                    "id": cid,
                    "object": "chat.completion",
                    "created": created,
                    "model": out["model"],
                    "choices": [
                        {
                            "index": 0,
                            "message": msg,
                            "finish_reason": out["finish_reason"],
                        }
                    ],
                    "usage": out["usage"],
                },
            )
            return

        # Streaming SSE response (supports real-time audio chunk forwarding)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        model_name = str(payload.get("model") or bridge.default_model)
        sent_role = False

        def on_audio_chunk(wav_bytes: bytes) -> None:
            nonlocal sent_role
            delta: dict[str, Any] = {
                "audio": {"data": base64.b64encode(wav_bytes).decode("ascii")}
            }
            if not sent_role:
                delta["role"] = "assistant"
                sent_role = True
            self._write_sse_obj(
                {
                    "id": cid,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model_name,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": None}],
                }
            )

        try:
            out = bridge.complete(payload, on_audio_wav_chunk=on_audio_chunk)
            delta_main: dict[str, Any] = {}
            if not sent_role:
                delta_main["role"] = "assistant"
            if out["content"]:
                delta_main["content"] = out["content"]
            if out["tool_calls"]:
                delta_main["tool_calls"] = out["tool_calls"]
            if delta_main:
                self._write_sse_obj(
                    {
                        "id": cid,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": out["model"],
                        "choices": [{"index": 0, "delta": delta_main, "finish_reason": None}],
                    }
                )
            self._write_sse_obj(
                {
                    "id": cid,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": out["model"],
                    "choices": [
                        {"index": 0, "delta": {}, "finish_reason": out["finish_reason"]}
                    ],
                    "usage": out["usage"],
                }
            )
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except Exception as exc:
            self._write_sse_obj({"error": {"message": str(exc), "type": "upstream_error"}})
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()


def main() -> int:
    parser = argparse.ArgumentParser(
        description="KV-Dive OpenAI-compatible bridge for MiniCPM-o 5.5 (llama-omni-server)."
    )
    parser.add_argument(
        "--host",
        default=os.environ.get("MINICPM_BRIDGE_HOST", "127.0.0.1"),
        help="Bind host (default: 127.0.0.1)",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=int(os.environ.get("MINICPM_BRIDGE_PORT", "18088")),
        help="Bind port (default: 18088)",
    )
    parser.add_argument(
        "--omni-http",
        default=os.environ.get("MINICPM_OMNI_HTTP", "http://127.0.0.1:18080"),
        help="Upstream llama-omni-server HTTP base URL (default: http://127.0.0.1:18080)",
    )
    parser.add_argument(
        "--omni-ws",
        default=os.environ.get("MINICPM_OMNI_WS", "ws://127.0.0.1:18080/backend"),
        help="Upstream llama-omni-server WebSocket URL (default: ws://127.0.0.1:18080/backend)",
    )
    parser.add_argument(
        "--model",
        default=os.environ.get("MINICPM_MODEL_ID", "minicpm-o-5.5"),
        help="Exposed OpenAI model ID (default: minicpm-o-5.5)",
    )
    parser.add_argument(
        "--max-slice-nums",
        type=int,
        default=int(os.environ.get("MINICPM_MAX_SLICE_NUMS", "4")),
        help="Vision HD slice budget passed to MiniCPM-o 5.5 (default: 4)",
    )
    args = parser.parse_args()

    bridge = MiniCpmBridge(
        omni_http_url=args.omni_http,
        omni_ws_url=args.omni_ws,
        default_model=args.model,
        max_slice_nums=args.max_slice_nums,
    )
    srv = MiniCpmBridgeServer((args.host, args.port), bridge)
    print(
        f"[minicpm-o-bridge] listening on http://{args.host}:{args.port} "
        f"(upstream ws={args.omni_ws}, http={args.omni_http}, slices={args.max_slice_nums})",
        flush=True,
    )
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
