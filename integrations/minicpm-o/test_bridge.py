#!/usr/bin/env python3
"""Offline unit and mock-server integration tests for `integrations/minicpm-o`."""
from __future__ import annotations

import base64
import hashlib
import http.client
import http.server
import io
import json
from pathlib import Path
import socket
import struct
import sys
import tempfile
import threading
import unittest
import wave

THIS_DIR = Path(__file__).resolve().parent
if str(THIS_DIR) not in sys.path:
    sys.path.insert(0, str(THIS_DIR))

import apply_to_llama_omni  # noqa: E402
import bridge  # noqa: E402


def _make_wav_16k_pcm16(samples: list[int]) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(16000)
        wf.writeframes(struct.pack(f"<{len(samples)}h", *samples))
    return buf.getvalue()


class _MockLlamaOmniBackend:
    """Deterministic local mock of `llama-omni-server` (HTTP + RFC 6455 WS `/backend`)."""

    def __init__(self, support_shared_chat: bool = False, cold_start_503: bool = False) -> None:
        self.support_shared_chat = support_shared_chat
        self.cold_start_503 = cold_start_503
        self.bootstrapped = not cold_start_503
        self.ws_turns: list[dict] = []
        self.http_chats: list[dict] = []
        self.closed_sessions: list[str] = []

        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", 0))
        self._sock.listen(16)
        self.port = self._sock.getsockname()[1]
        self._stop = False
        self._thread = threading.Thread(target=self._accept_loop, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._stop = True
        try:
            self._sock.close()
        except OSError:
            pass

    def _accept_loop(self) -> None:
        while not self._stop:
            try:
                conn, _ = self._sock.accept()
            except OSError:
                break
            threading.Thread(target=self._handle_conn, args=(conn,), daemon=True).start()

    @staticmethod
    def _ws_send_json(conn: socket.socket, obj: dict) -> None:
        payload = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        hdr = bytearray([0x81])
        n = len(payload)
        if n < 126:
            hdr.append(n)
        elif n < 65536:
            hdr.append(126)
            hdr.extend(struct.pack("!H", n))
        else:
            hdr.append(127)
            hdr.extend(struct.pack("!Q", n))
        conn.sendall(bytes(hdr) + payload)

    @staticmethod
    def _ws_recv_json(conn: socket.socket, extra: bytearray) -> dict | None:
        def read_exact(k: int) -> bytes:
            while len(extra) < k:
                chunk = conn.recv(4096)
                if not chunk:
                    raise ConnectionError("EOF")
                extra.extend(chunk)
            out = bytes(extra[:k])
            del extra[:k]
            return out

        h = read_exact(2)
        opcode = h[0] & 0x0F
        masked = bool(h[1] & 0x80)
        length = h[1] & 0x7F
        if length == 126:
            length = struct.unpack("!H", read_exact(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", read_exact(8))[0]
        mask = read_exact(4) if masked else b""
        data = read_exact(length) if length else b""
        if masked:
            data = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
        if opcode == 0x8:
            return None
        return json.loads(data.decode("utf-8"))

    def _handle_conn(self, conn: socket.socket) -> None:
        try:
            buf = bytearray()
            while b"\r\n\r\n" not in buf:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                buf.extend(chunk)
            sep = buf.index(b"\r\n\r\n")
            hdr_text = bytes(buf[:sep]).decode("iso-8859-1")
            extra = bytearray(buf[sep + 4 :])
            lines = hdr_text.split("\r\n")
            method, path, _ = lines[0].split(" ", 2)
            headers: dict[str, str] = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()

            if headers.get("upgrade", "").lower() == "websocket" and path == "/backend":
                accept = base64.b64encode(
                    hashlib.sha1(
                        (headers["sec-websocket-key"] + bridge.WS_GUID).encode("ascii")
                    ).digest()
                ).decode("ascii")
                conn.sendall(
                    (
                        "HTTP/1.1 101 Switching Protocols\r\n"
                        "Upgrade: websocket\r\n"
                        "Connection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
                    ).encode("ascii")
                )
                init_msg = self._ws_recv_json(conn, extra)
                if not init_msg:
                    return
                self.bootstrapped = True
                self._ws_send_json(
                    conn, {"type": "session.created", "session_id": "sess_mock_1"}
                )
                app_msg = self._ws_recv_json(conn, extra)
                if not app_msg:
                    return
                inp = app_msg.get("input") or {}
                self.ws_turns.append({"init": init_msg, "input": inp})
                want_tts = bool(inp.get("use_tts_template"))
                self._ws_send_json(
                    conn,
                    {
                        "type": "response.output.delta",
                        "kind": "text",
                        "text": "<think>internal check</think>Screen OK.",
                    },
                )
                if want_tts:
                    f32_audio = base64.b64encode(
                        struct.pack("<4f", 0.0, 0.25, -0.25, 0.5)
                    ).decode("ascii")
                    self._ws_send_json(
                        conn,
                        {
                            "type": "response.output.delta",
                            "kind": "audio",
                            "audio": f32_audio,
                        },
                    )
                self._ws_send_json(
                    conn,
                    {
                        "type": "response.done",
                        "text": "<think>internal check</think>Screen OK.",
                        "metrics": {"n_tokens": 6},
                    },
                )
                return

            content_len = int(headers.get("content-length") or "0")
            while len(extra) < content_len:
                chunk = conn.recv(4096)
                if not chunk:
                    break
                extra.extend(chunk)
            body_bytes = bytes(extra[:content_len])

            def send_http(code: int, status_text: str, obj: dict) -> None:
                raw = json.dumps(obj).encode("utf-8")
                conn.sendall(
                    f"HTTP/1.1 {code} {status_text}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Content-Length: {len(raw)}\r\n"
                    f"Connection: close\r\n\r\n".encode("ascii")
                    + raw
                )

            if method == "GET" and path == "/health":
                send_http(200, "OK", {"status": "ok"})
            elif method == "POST" and path.startswith("/sessions/"):
                sid = path.split("/")[2]
                self.closed_sessions.append(sid)
                send_http(200, "OK", {"ok": True})
            elif method == "POST" and path == "/v1/chat/completions":
                if not self.support_shared_chat:
                    send_http(404, "Not Found", {"error": "not found"})
                    return
                if not self.bootstrapped:
                    send_http(
                        503,
                        "Service Unavailable",
                        {
                            "error": {
                                "message": "Shared MiniCPM-o model not initialized yet; open /backend session first"
                            }
                        },
                    )
                    return
                req_json = json.loads(body_bytes.decode("utf-8"))
                self.http_chats.append(req_json)
                send_http(
                    200,
                    "OK",
                    {
                        "id": "omni-shared-chat",
                        "object": "chat.completion",
                        "choices": [
                            {
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "<think>\n\n</think>\n\n<tool_call><list_windows><foreground_only>true</foreground_only></list_windows></tool_call>",
                                },
                                "finish_reason": "stop",
                            }
                        ],
                        "usage": {"prompt_tokens": 120, "completion_tokens": 12, "total_tokens": 132},
                    },
                )
            else:
                send_http(404, "Not Found", {"error": "unknown route"})
        finally:
            try:
                conn.close()
            except OSError:
                pass


class MiniCpmBridgeTests(unittest.TestCase):
    def test_strips_closed_and_truncated_think_blocks(self) -> None:
        self.assertEqual(
            bridge.strip_think_blocks("<think>step 1\nstep 2</think>\n{\"route\":\"direct\"}"),
            "{\"route\":\"direct\"}",
        )
        self.assertEqual(
            bridge.strip_think_blocks("Answer first.<think>truncated without close"),
            "Answer first.",
        )

    def test_parses_json_and_xml_tool_calls(self) -> None:
        prose1, calls1 = bridge.parse_minicpm_tool_calls(
            'Checking windows.\n<tool_call>{"name": "list_windows", "arguments": {"foreground_only": false}}</tool_call>'
        )
        self.assertEqual(prose1, "Checking windows.")
        self.assertEqual(len(calls1), 1)
        self.assertEqual(calls1[0]["function"]["name"], "list_windows")
        self.assertEqual(json.loads(calls1[0]["function"]["arguments"]), {"foreground_only": False})

        prose2, calls2 = bridge.parse_minicpm_tool_calls(
            "<tool_call><click_point><x>512</x><y>340</y></click_point></tool_call>"
        )
        self.assertEqual(prose2, "")
        self.assertEqual(len(calls2), 1)
        self.assertEqual(calls2[0]["function"]["name"], "click_point")
        self.assertEqual(json.loads(calls2[0]["function"]["arguments"]), {"x": 512, "y": 340})

        _, calls3 = bridge.parse_minicpm_tool_calls("<tool_call><list_windows/></tool_call>")
        self.assertEqual(len(calls3), 1)
        self.assertEqual(calls3[0]["function"]["name"], "list_windows")
        self.assertEqual(json.loads(calls3[0]["function"]["arguments"]), {})

    def test_audio_format_conversions_and_long_context_folding(self) -> None:
        wav_bytes = _make_wav_16k_pcm16([0, 16384, -16384, 32767])
        wav_b64 = base64.b64encode(wav_bytes).decode("ascii")
        f32_b64 = bridge.input_audio_b64_to_omni_f32_16k_b64(f"data:audio/wav;base64,{wav_b64}")
        floats = struct.unpack("<4f", base64.b64decode(f32_b64))
        self.assertAlmostEqual(floats[1], 0.5, places=3)
        self.assertAlmostEqual(floats[2], -0.5, places=3)

        out_wav = bridge.omni_f32_24k_b64_to_pcm16_bytes(f32_b64, prepend_wav_header=True)
        self.assertEqual(out_wav[:4], b"RIFF")
        sample_rate = struct.unpack("<I", out_wav[24:28])[0]
        self.assertEqual(sample_rate, 24000)
        self.assertEqual(len(out_wav), 44 + 8)

        long_uia = "UIA_NODE " * 300  # 2700 chars > 1200 stock ws_handler cap
        _, ws_msgs, has_img, has_aud = bridge.prepare_request_messages(
            [{"role": "user", "content": long_uia}], tools=None
        )
        self.assertFalse(has_img)
        self.assertFalse(has_aud)
        self.assertEqual(ws_msgs[0]["role"], "system")
        self.assertIn("UIA_NODE", ws_msgs[0]["content"])
        self.assertLessEqual(len(ws_msgs[1]["content"]), 1100)

    def test_end_to_end_stock_ws_multimodal_and_audio_sse(self) -> None:
        mock = _MockLlamaOmniBackend(support_shared_chat=False)
        b = bridge.MiniCpmBridge(
            omni_http_url=f"http://127.0.0.1:{mock.port}",
            omni_ws_url=f"ws://127.0.0.1:{mock.port}/backend",
        )
        srv = bridge.MiniCpmBridgeServer(("127.0.0.1", 0), b)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
            req_body = json.dumps(
                {
                    "model": "minicpm-o-5.5",
                    "stream": True,
                    "modalities": ["text", "audio"],
                    "messages": [
                        {
                            "role": "user",
                            "content": [
                                {"type": "text", "text": "What is on screen?"},
                                {
                                    "type": "image_url",
                                    "image_url": {"url": "data:image/jpeg;base64,/9j/4AAQ"},
                                },
                            ],
                        }
                    ],
                }
            ).encode("utf-8")
            conn.request(
                "POST",
                "/v1/chat/completions",
                body=req_body,
                headers={"Content-Type": "application/json"},
            )
            resp = conn.getresponse()
            self.assertEqual(resp.status, 200)
            raw_sse = resp.read().decode("utf-8")
            conn.close()

            events = []
            saw_done = False
            for line in raw_sse.splitlines():
                if line.startswith("data: "):
                    data = line[6:].strip()
                    if data == "[DONE]":
                        saw_done = True
                    else:
                        events.append(json.loads(data))
            self.assertTrue(saw_done)
            text_acc = "".join(
                ev["choices"][0]["delta"].get("content", "") for ev in events if ev.get("choices")
            )
            self.assertEqual(text_acc, "Screen OK.")
            audio_chunks = [
                base64.b64decode(ev["choices"][0]["delta"]["audio"]["data"])
                for ev in events
                if ev.get("choices") and "audio" in ev["choices"][0]["delta"]
            ]
            self.assertEqual(len(audio_chunks), 1)
            self.assertEqual(audio_chunks[0][:4], b"RIFF")
            self.assertEqual(len(mock.ws_turns), 1)
            self.assertIn("sess_mock_1", mock.closed_sessions)
        finally:
            srv.shutdown()
            srv.server_close()
            mock.close()

    def test_shared_chat_cold_start_bootstrap_and_xml_tool_translation(self) -> None:
        mock = _MockLlamaOmniBackend(support_shared_chat=True, cold_start_503=True)
        b = bridge.MiniCpmBridge(
            omni_http_url=f"http://127.0.0.1:{mock.port}",
            omni_ws_url=f"ws://127.0.0.1:{mock.port}/backend",
        )
        out = b.complete(
            {
                "model": "minicpm-o-5.5",
                "messages": [{"role": "user", "content": "Open browser"}],
                "tools": [
                    {
                        "type": "function",
                        "function": {
                            "name": "list_windows",
                            "parameters": {
                                "type": "object",
                                "properties": {"foreground_only": {"type": "boolean"}},
                            },
                        },
                    }
                ],
            }
        )
        mock.close()
        self.assertTrue(mock.bootstrapped)
        self.assertEqual(len(mock.http_chats), 1)
        self.assertEqual(out["finish_reason"], "tool_calls")
        self.assertEqual(out["tool_calls"][0]["function"]["name"], "list_windows")
        self.assertEqual(
            json.loads(out["tool_calls"][0]["function"]["arguments"]),
            {"foreground_only": True},
        )

    def test_media_turn_folds_text_into_system_and_historical_image_keeps_fastpath(self) -> None:
        # 1. Active media turn must fold user prompt text into `system` because
        # upstream `llama-omni-server` drops `user_text` whenever image/audio is present.
        flat, ws_msgs, has_img, has_aud = bridge.prepare_request_messages(
            [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Read the exact invoice code."},
                        {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}},
                    ],
                }
            ],
            tools=None,
        )
        self.assertTrue(has_img)
        self.assertFalse(has_aud)
        self.assertEqual(ws_msgs[0]["role"], "system")
        self.assertIn("Read the exact invoice code.", ws_msgs[0]["content"])
        self.assertEqual(ws_msgs[1]["role"], "user")
        self.assertEqual(ws_msgs[1]["content"][0]["type"], "image_url")
        self.assertEqual(len(flat), 1)

        # 2. Historical image in prior messages must NOT force subsequent text-only
        # turns off the shared-weight `/v1/chat/completions` KV-cache fast path.
        _, _, has_img2, has_aud2 = bridge.prepare_request_messages(
            [
                {"role": "system", "content": "Desktop agent."},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Old screenshot"},
                        {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}},
                    ],
                },
                {"role": "assistant", "content": "Saw invoice."},
                {"role": "user", "content": "Reply READY."},
            ],
            tools=None,
        )
        self.assertFalse(has_img2)
        self.assertFalse(has_aud2)

    def test_middle_history_trim_preserves_leading_system_prompt(self) -> None:
        sys_msg = {"role": "system", "content": "SYSTEM_TOOLS_PREFIX " * 400}
        msgs = [sys_msg, {"role": "user", "content": "INITIAL_USER_GOAL"}]
        for i in range(40):
            msgs.append({"role": "assistant", "content": f"step_{i} " + ("x" * 1200)})
            msgs.append({"role": "user", "content": f"obs_{i} " + ("y" * 1200)})
        trimmed = bridge._trim_flat_messages_preserving_system(msgs, max_prompt_tokens=6000)
        self.assertEqual(trimmed[0], sys_msg)
        self.assertEqual(trimmed[1]["content"], "INITIAL_USER_GOAL")
        self.assertIn("obs_39", trimmed[-1]["content"])
        self.assertLess(len(trimmed), len(msgs))

        # Single oversized observation (e.g. huge webpage dump) must also be bounded
        # without touching the leading system prompt.
        huge_msgs = [
            sys_msg,
            {"role": "user", "content": "Inspect web page"},
            {"role": "user", "content": "HEAD_MARKER " + ("z" * 40000) + " TAIL_MARKER"},
        ]
        trimmed_huge = bridge._trim_flat_messages_preserving_system(huge_msgs, max_prompt_tokens=5000)
        self.assertEqual(trimmed_huge[0], sys_msg)
        self.assertIn("HEAD_MARKER", trimmed_huge[-1]["content"])
        self.assertIn("TAIL_MARKER", trimmed_huge[-1]["content"])
        self.assertLessEqual(
            sum(bridge._estimate_tokens(m["content"]) for m in trimmed_huge),
            5100,
        )

    def test_apply_and_revert_llama_omni_patch_idempotent(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            srv_dir = Path(td) / "tools" / "server"
            srv_dir.mkdir(parents=True)
            cpp = srv_dir / "server-omni.cpp"
            original = (
                "int main() {\n"
                '    svr.Get("/health", [](const httplib::Request &, httplib::Response & res) {});\n'
                f"{apply_to_llama_omni.ANCHOR}\n"
                "        handle_ws_backend();\n"
                "    });\n"
                "}\n"
            )
            cpp.write_text(original, encoding="utf-8")
            self.assertTrue(apply_to_llama_omni.apply_patch(cpp))
            self.assertFalse(apply_to_llama_omni.apply_patch(cpp))
            self.assertIn(apply_to_llama_omni.MARKER_BEGIN, cpp.read_text(encoding="utf-8"))
            self.assertTrue(apply_to_llama_omni.revert_patch(cpp))
            self.assertFalse(apply_to_llama_omni.revert_patch(cpp))
            self.assertEqual(cpp.read_text(encoding="utf-8"), original)


if __name__ == "__main__":
    unittest.main()
