#!/usr/bin/env python3
"""Reproducible Voice & Bilingual ASR Regression Benchmark for KV-Dive.

Generates temporary spoken WAV fixtures (never committed to git) covering:
  - Suite A: Bilingual Chinese+English & technical hotword commands
  - Suite B: Mid-sentence thinking pauses (600 ms) verifying adaptive VAD anti-cut
  - Suite C: Ambient noise / short filler bursts verifying chatter-guard anti-false-trigger
  - Suite D: Cloud/Omni HTTP ASR (`openai-audio` & `omni-chat`), prompt hotword injection,
             HTTP-500 fallback to local SenseVoice, and zero-local-asset cloud voice mode

Usage:
  python3 benchmarks/voice_asr_bench.py --bin /path/to/kv-dive [--audio-dir /path/to/audio] [--json-out report.json]
"""
from __future__ import annotations

import argparse
import base64
import http.server
import json
import math
import os
import platform
import re
import shutil
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import wave
from pathlib import Path
from typing import Any


SAMPLE_RATE = 16000


def write_pcm16_wav(path: Path, samples: list[int], sample_rate: int = SAMPLE_RATE) -> None:
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(struct.pack(f"<{len(samples)}h", *samples))


def read_pcm16_wav(path: Path) -> tuple[int, list[int]]:
    with wave.open(str(path), "rb") as wf:
        sr = wf.getframerate()
        ch = wf.getnchannels()
        sw = wf.getsampwidth()
        raw = wf.readframes(wf.getnframes())
    if sw != 2:
        raise ValueError(f"Expected 16-bit PCM WAV, got width={sw}")
    count = len(raw) // 2
    vals = list(struct.unpack(f"<{count}h", raw))
    if ch > 1:
        mono = []
        for i in range(0, len(vals), ch):
            mono.append(int(sum(vals[i : i + ch]) / ch))
        vals = mono
    if sr != SAMPLE_RATE and vals:
        ratio = sr / SAMPLE_RATE
        out_len = max(1, int(round(len(vals) / ratio)))
        resampled = []
        for i in range(out_len):
            pos = i * ratio
            idx = int(pos)
            frac = pos - idx
            a = vals[min(idx, len(vals) - 1)]
            b = vals[min(idx + 1, len(vals) - 1)]
            resampled.append(int(round(a + (b - a) * frac)))
        return SAMPLE_RATE, resampled
    return sr, vals


def silence_samples(ms: int) -> list[int]:
    return [0] * int(SAMPLE_RATE * ms / 1000)


def trim_silence(samples: list[int], thresh: int = 350, pad_ms: int = 20) -> list[int]:
    """Strip leading/trailing TTS padding so synthetic mid-sentence pause lengths are exact."""
    if not samples:
        return samples
    lo = 0
    hi = len(samples) - 1
    while lo < hi and abs(samples[lo]) < thresh:
        lo += 1
    while hi > lo and abs(samples[hi]) < thresh:
        hi -= 1
    pad = int(SAMPLE_RATE * pad_ms / 1000)
    return samples[max(0, lo - pad) : min(len(samples), hi + pad + 1)]


def synth_speech_like_burst(ms: int, amp: float = 0.25, f0: float = 185.0) -> list[int]:
    """Deterministic voiced-formant synthetic audio for headless/no-TTS fallback."""
    n = int(SAMPLE_RATE * ms / 1000)
    out: list[int] = []
    for i in range(n):
        t = i / SAMPLE_RATE
        env = min(1.0, i / 240.0, (n - 1 - i) / 240.0)
        sig = (
            0.55 * math.sin(2 * math.pi * f0 * t)
            + 0.30 * math.sin(2 * math.pi * (f0 * 2.02) * t)
            + 0.15 * math.sin(2 * math.pi * (f0 * 3.97) * t)
        )
        v = max(-32767, min(32767, int(sig * env * amp * 32767)))
        out.append(v)
    return out


def synth_tts_pcm16(text: str, tmp_dir: Path, idx: int) -> tuple[list[int], str]:
    """Synthesize spoken 16 kHz mono PCM using OS TTS when available, else speech-like formant."""
    sys_name = platform.system().lower()
    raw_wav = tmp_dir / f"tts_{idx}.wav"
    if sys_name == "windows":
        has_cjk = any("\u4e00" <= c <= "\u9fff" for c in text)
        voice_pick = (
            "$v = $s.GetInstalledVoices() | Where-Object { $_.Enabled -and $_.VoiceInfo.Culture.Name -like 'zh*' } | Select-Object -First 1; "
            "if ($v) { $s.SelectVoice($v.VoiceInfo.Name) }; "
            if has_cjk
            else ""
        )
        ps = (
            "Add-Type -AssemblyName System.Speech; "
            "$s = New-Object System.Speech.Synthesis.SpeechSynthesizer; "
            "$s.Rate = 0; "
            + voice_pick
            + f"$s.SetOutputToWaveFile('{str(raw_wav).replace(chr(39), chr(39)*2)}'); "
            f"$s.Speak('{text.replace(chr(39), chr(39)*2)}'); "
            "$s.Dispose()"
        )
        r = subprocess.run(
            ["powershell", "-NoProfile", "-Command", ps],
            capture_output=True,
            text=True,
            timeout=25,
        )
        if r.returncode == 0 and raw_wav.is_file() and raw_wav.stat().st_size > 1000:
            _, pcm = read_pcm16_wav(raw_wav)
            return pcm, "windows-sapi"
    elif sys_name == "darwin" and shutil.which("say"):
        aiff = tmp_dir / f"tts_{idx}.aiff"
        r = subprocess.run(
            ["say", "-o", str(aiff), "--data-format=LEI16@16000", text],
            capture_output=True,
            timeout=25,
        )
        if r.returncode == 0 and aiff.is_file() and shutil.which("afconvert"):
            r2 = subprocess.run(
                ["afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", str(aiff), str(raw_wav)],
                capture_output=True,
                timeout=15,
            )
            if r2.returncode == 0 and raw_wav.is_file():
                _, pcm = read_pcm16_wav(raw_wav)
                return pcm, "macos-say"
    elif shutil.which("espeak-ng") or shutil.which("espeak"):
        bin_name = "espeak-ng" if shutil.which("espeak-ng") else "espeak"
        voice = "cmn" if any("\u4e00" <= c <= "\u9fff" for c in text) else "en"
        r = subprocess.run(
            [bin_name, "-v", voice, "-w", str(raw_wav), text],
            capture_output=True,
            timeout=20,
        )
        if r.returncode == 0 and raw_wav.is_file() and raw_wav.stat().st_size > 1000:
            _, pcm = read_pcm16_wav(raw_wav)
            return pcm, bin_name
    return synth_speech_like_burst(max(900, min(2200, len(text) * 85))), "synthetic-formant"


def normalize_for_cer(text: str) -> str:
    s = text.lower()
    s = re.sub(r"[\s\.,!?;:\"'`()\[\]{}\-_/\\，。！？；：、“”‘’（）【】《》、]+", "", s)
    return s


def levenshtein(a: str, b: str) -> int:
    if a == b:
        return 0
    if not a:
        return len(b)
    if not b:
        return len(a)
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cost = 0 if ca == cb else 1
            cur.append(min(cur[j - 1] + 1, prev[j] + 1, prev[j - 1] + cost))
        prev = cur
    return prev[-1]


def compute_cer(ref: str, hyp: str) -> float:
    r = normalize_for_cer(ref)
    h = normalize_for_cer(hyp)
    if not r:
        return 0.0 if not h else 1.0
    return min(1.0, levenshtein(r, h) / len(r))


def run_replay_wav(
    bin_path: Path,
    wav_path: Path,
    *,
    env_overrides: dict[str, str],
    context_vocab: str | None = None,
    timeout_s: float = 45.0,
) -> tuple[int, dict[str, Any] | None, str]:
    cmd = [str(bin_path), "--replay-wav", str(wav_path)]
    if context_vocab:
        cmd += ["--context-vocab", context_vocab]
    env = os.environ.copy()
    env.update(env_overrides)
    r = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", env=env, timeout=timeout_s)
    payload = None
    out = (r.stdout or "").strip()
    if out:
        idx = out.find("{")
        if idx >= 0:
            try:
                payload = json.loads(out[idx:])
            except json.JSONDecodeError:
                payload = None
    return r.returncode, payload, (r.stderr or "").strip()


class MockAsrState:
    def __init__(self) -> None:
        self.fail_next = False
        self.openai_calls: list[dict[str, Any]] = []
        self.omni_calls: list[dict[str, Any]] = []
        self.reply_text = "把 Excalidraw 里的 3. Pending 改成 Shipped"


def start_mock_asr_server(state: MockAsrState) -> tuple[socketserver.TCPServer, int]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            if state.fail_next:
                self.send_response(500)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error":"simulated upstream 500"}')
                return

            if self.path.endswith("/audio/transcriptions"):
                text_body = body.decode("utf-8", errors="ignore")
                has_wav = b"RIFF" in body and b"WAVE" in body
                prompt_match = re.search(r'name="prompt"\r\n\r\n(.*?)\r\n--', text_body, re.DOTALL)
                state.openai_calls.append({
                    "path": self.path,
                    "has_wav": has_wav,
                    "prompt": prompt_match.group(1) if prompt_match else "",
                    "auth": self.headers.get("Authorization", ""),
                })
                resp = json.dumps({"text": state.reply_text}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(resp)
                return

            if self.path.endswith("/chat/completions"):
                parsed = json.loads(body.decode("utf-8", errors="replace"))
                msgs = parsed.get("messages", [])
                joined = json.dumps(msgs, ensure_ascii=False)
                has_audio = "input_audio" in joined
                state.omni_calls.append({
                    "path": self.path,
                    "model": parsed.get("model", ""),
                    "has_audio": has_audio,
                    "messages_json": joined[:400],
                    "auth": self.headers.get("Authorization", ""),
                })
                resp = json.dumps({
                    "choices": [{"message": {"content": state.reply_text}}]
                }).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(resp)
                return

            self.send_response(404)
            self.end_headers()

    class ReusableServer(socketserver.TCPServer):
        allow_reuse_address = True

    srv = ReusableServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


BILINGUAL_CASES = [
    {
        "id": "A1_ppt_pending_shipped",
        "text": "把 Excalidraw 里的 Pending 改成 Shipped",
        "entities": ["Excalidraw", "Pending", "Shipped"],
        "vocab": "Excalidraw, 3. Pending, Shipped, Q4 Roadmap",
    },
    {
        "id": "A2_github_issues",
        "text": "打开 GitHub 上 kvmem 的 Issues 页面",
        "entities": ["GitHub", "kvmem", "Issues"],
        "vocab": "GitHub, kvmem, kvdive, Issues",
    },
    {
        "id": "A3_obsidian_budget",
        "text": "帮我在 Obsidian 里打开 Q4 预算文档",
        "entities": ["Obsidian", "Q4"],
        "vocab": "Obsidian, Q4_Budget.xlsx, KV-Dive",
    },
    {
        "id": "A4_kvdive_export_pdf",
        "text": "用 KV-Dive 把 Word 简报导出成 PDF",
        "entities": ["KV-Dive", "Word", "PDF"],
        "vocab": "KV-Dive, Word, PDF, summary.docx",
    },
    {
        "id": "A5_chrome_postgres",
        "text": "打开 Chrome 搜索 PostgreSQL 词条",
        "entities": ["Chrome", "PostgreSQL"],
        "vocab": "Chrome, PostgreSQL, Wikipedia",
    },
]


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    if hasattr(sys.stderr, "reconfigure"):
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description="KV-Dive Voice & Bilingual ASR Regression Harness")
    ap.add_argument("--bin", required=True, help="Path to kv-dive executable")
    ap.add_argument("--audio-dir", default="", help="Optional DIVE_AUDIO_DIR containing local Silero/SenseVoice assets")
    ap.add_argument("--json-out", default="", help="Optional path to write full JSON scorecard")
    args = ap.parse_args()

    bin_path = Path(args.bin).resolve()
    if not bin_path.is_file():
        print(f"ERROR: binary not found: {bin_path}", file=sys.stderr)
        return 2

    base_env: dict[str, str] = {}
    if args.audio_dir:
        base_env["DIVE_AUDIO_DIR"] = str(Path(args.audio_dir).resolve())

    with tempfile.TemporaryDirectory(prefix="kvdive_voice_bench_") as td:
        tmp = Path(td)
        report: dict[str, Any] = {
            "platform": platform.system().lower(),
            "binary": str(bin_path),
            "tts_engine": "",
            "suite_a_local_baseline": [],
            "suite_b_pause_anti_cut": {},
            "suite_c_chatter_rejection": {},
            "suite_d_cloud_and_fallback": {},
        }

        has_local_assets = bool(args.audio_dir) and any(
            (Path(args.audio_dir) / name).exists()
            for name in ("silero_vad.onnx", "sense-voice")
        )

        # Build bilingual WAV fixtures
        case_wavs: list[tuple[dict[str, Any], Path]] = []
        tts_used = ""
        for idx, case in enumerate(BILINGUAL_CASES):
            pcm, engine = synth_tts_pcm16(case["text"], tmp, idx)
            tts_used = engine
            full = silence_samples(450) + pcm + silence_samples(1100)
            wp = tmp / f"{case['id']}.wav"
            write_pcm16_wav(wp, full)
            case_wavs.append((case, wp))
        report["tts_engine"] = tts_used

        # Suite A: Local SenseVoice baseline (raw vs context-repaired)
        if has_local_assets:
            raw_cers: list[float] = []
            rep_cers: list[float] = []
            raw_ent_hits = 0
            rep_ent_hits = 0
            total_ents = 0
            latencies: list[int] = []
            for case, wp in case_wavs:
                rc, payload, err = run_replay_wav(
                    bin_path,
                    wp,
                    env_overrides={**base_env, "DIVE_ASR_BACKEND": "sensevoice"},
                    context_vocab=case["vocab"],
                )
                segs = (payload or {}).get("segments", [])
                raw_txt = " ".join(s.get("raw_asr", "") for s in segs if not s.get("chatter_filtered")).strip()
                rep_txt = " ".join(s.get("repaired_asr", "") for s in segs if not s.get("chatter_filtered")).strip()
                asr_ms = sum(int(s.get("asr_ms", 0)) for s in segs)
                if asr_ms > 0:
                    latencies.append(asr_ms)
                raw_cer = compute_cer(case["text"], raw_txt)
                rep_cer = compute_cer(case["text"], rep_txt)
                raw_cers.append(raw_cer)
                rep_cers.append(rep_cer)
                for ent in case["entities"]:
                    total_ents += 1
                    if ent.lower() in raw_txt.lower():
                        raw_ent_hits += 1
                    if ent.lower() in rep_txt.lower():
                        rep_ent_hits += 1
                report["suite_a_local_baseline"].append({
                    "id": case["id"],
                    "rc": rc,
                    "ref": case["text"],
                    "raw_asr": raw_txt,
                    "repaired_asr": rep_txt,
                    "raw_cer": round(raw_cer, 3),
                    "repaired_cer": round(rep_cer, 3),
                    "asr_ms": asr_ms,
                    "segments": len(segs),
                    "err": err[:160] if rc != 0 else "",
                })
            report["suite_a_summary"] = {
                "cases": len(case_wavs),
                "mean_raw_cer": round(sum(raw_cers) / max(1, len(raw_cers)), 3),
                "mean_repaired_cer": round(sum(rep_cers) / max(1, len(rep_cers)), 3),
                "raw_entity_acc": round(raw_ent_hits / max(1, total_ents), 3),
                "repaired_entity_acc": round(rep_ent_hits / max(1, total_ents), 3),
                "median_asr_ms": sorted(latencies)[len(latencies) // 2] if latencies else 0,
            }

            # Suite B: Adaptive pause anti-cut (520ms exact mid-sentence hesitation after trimming TTS silence padding)
            p1_raw, _ = synth_tts_pcm16("open Chrome and", tmp, 101)
            p2_raw, _ = synth_tts_pcm16("check the latest GitHub release", tmp, 102)
            p1 = trim_silence(p1_raw)
            p2 = trim_silence(p2_raw)
            pause_wav = tmp / "B1_pause_520ms.wav"
            write_pcm16_wav(
                pause_wav,
                silence_samples(400) + p1 + silence_samples(520) + p2 + silence_samples(1200),
            )
            rc_b, pay_b, err_b = run_replay_wav(
                bin_path,
                pause_wav,
                env_overrides={**base_env, "DIVE_ASR_BACKEND": "sensevoice"},
            )
            segs_b = [s for s in (pay_b or {}).get("segments", []) if not s.get("chatter_filtered")]
            report["suite_b_pause_anti_cut"] = {
                "rc": rc_b,
                "active_segments": len(segs_b),
                "merged_single_utterance": len(segs_b) == 1,
                "adaptive_merges": sum(int(s.get("adaptive_merges", 0)) for s in segs_b),
                "text": " | ".join(s.get("repaired_asr", "") for s in segs_b),
                "err": err_b[:160] if rc_b != 0 else "",
            }

            # Suite C: Ambient chatter / short filler rejection (clean filler + low-energy click)
            filler_raw, _ = synth_tts_pcm16("um", tmp, 201)
            filler_pcm = trim_silence(filler_raw)
            chatter_wav = tmp / "C1_chatter_filler.wav"
            write_pcm16_wav(
                chatter_wav,
                silence_samples(450)
                + filler_pcm
                + silence_samples(1200)
                + synth_speech_like_burst(180, amp=0.04)
                + silence_samples(1000),
            )
            rc_c, pay_c, err_c = run_replay_wav(
                bin_path,
                chatter_wav,
                env_overrides={**base_env, "DIVE_ASR_BACKEND": "sensevoice"},
            )
            segs_c = (pay_c or {}).get("segments", [])
            unfiltered_c = [s for s in segs_c if not s.get("chatter_filtered")]
            report["suite_c_chatter_rejection"] = {
                "rc": rc_c,
                "total_segments": len(segs_c),
                "false_triggers": len(unfiltered_c),
                "passed": rc_c == 0 and len(unfiltered_c) == 0,
                "texts": [s.get("raw_asr", "") for s in segs_c],
                "err": err_c[:160] if rc_c != 0 else "",
            }

        # Suite D: Cloud HTTP (`openai-audio` + `omni-chat`), hotword prompt injection,
        # HTTP 500 fallback, AND zero-local-asset cloud voice check!
        mock_state = MockAsrState()
        srv, port = start_mock_asr_server(mock_state)
        try:
            probe_wav = case_wavs[0][1]
            vocab_str = BILINGUAL_CASES[0]["vocab"]
            mock_url = f"http://127.0.0.1:{port}"

            # D1: openai-audio with local assets (tests hotword prompt injection + high-accuracy output)
            d1_ok = False
            if has_local_assets:
                rc1, pay1, err1 = run_replay_wav(
                    bin_path,
                    probe_wav,
                    env_overrides={
                        **base_env,
                        "DIVE_ASR_BACKEND": "openai-audio",
                        "DIVE_ASR_URL": mock_url,
                        "DIVE_ASR_MODEL": "whisper-large-v3-turbo",
                        "DIVE_ASR_API_KEY": "test-cloud-token",
                    },
                    context_vocab=vocab_str,
                )
                segs1 = (pay1 or {}).get("segments", [])
                got1 = " ".join(s.get("repaired_asr", "") for s in segs1)
                prompt_sent = any("Excalidraw" in c.get("prompt", "") for c in mock_state.openai_calls)
                d1_ok = rc1 == 0 and "Shipped" in got1 and prompt_sent
                report["suite_d_cloud_and_fallback"]["D1_openai_audio_hotwords"] = {
                    "passed": d1_ok,
                    "rc": rc1,
                    "calls": len(mock_state.openai_calls),
                    "prompt_injected": prompt_sent,
                    "text": got1,
                    "err": err1[:160] if rc1 != 0 else "",
                }

                # D2: omni-chat multimodal audio endpoint
                rc2, pay2, err2 = run_replay_wav(
                    bin_path,
                    probe_wav,
                    env_overrides={
                        **base_env,
                        "DIVE_ASR_BACKEND": "omni-chat",
                        "DIVE_ASR_URL": mock_url,
                        "DIVE_ASR_MODEL": "qwen-omni-turbo",
                        "DIVE_ASR_API_KEY": "test-omni-token",
                    },
                    context_vocab=vocab_str,
                )
                segs2 = (pay2 or {}).get("segments", [])
                got2 = " ".join(s.get("repaired_asr", "") for s in segs2)
                d2_ok = rc2 == 0 and "Shipped" in got2 and any(c.get("has_audio") for c in mock_state.omni_calls)
                report["suite_d_cloud_and_fallback"]["D2_omni_chat_audio"] = {
                    "passed": d2_ok,
                    "rc": rc2,
                    "calls": len(mock_state.omni_calls),
                    "text": got2,
                    "err": err2[:160] if rc2 != 0 else "",
                }

                # D3: HTTP 500 graceful fallback to local SenseVoice
                mock_state.fail_next = True
                rc3, pay3, err3 = run_replay_wav(
                    bin_path,
                    probe_wav,
                    env_overrides={
                        **base_env,
                        "DIVE_ASR_BACKEND": "openai-audio",
                        "DIVE_ASR_URL": mock_url,
                        "DIVE_ASR_MODEL": "whisper-large-v3-turbo",
                        "DIVE_ASR_API_KEY": "test-cloud-token",
                        "DIVE_ASR_FALLBACK": "1",
                    },
                    context_vocab=vocab_str,
                )
                mock_state.fail_next = False
                segs3 = (pay3 or {}).get("segments", [])
                got3 = " ".join(s.get("repaired_asr", "") for s in segs3).strip()
                report["suite_d_cloud_and_fallback"]["D3_http_500_local_fallback"] = {
                    "passed": rc3 == 0 and bool(got3),
                    "rc": rc3,
                    "fallback_text": got3,
                    "err": err3[:160] if rc3 != 0 else "",
                }

            # D4: ZERO local audio assets (empty DIVE_AUDIO_DIR + cloud openai-audio)
            empty_audio = tmp / "empty_audio"
            empty_audio.mkdir()
            mock_state.openai_calls.clear()
            rc4, pay4, err4 = run_replay_wav(
                bin_path,
                probe_wav,
                env_overrides={
                    "DIVE_AUDIO_DIR": str(empty_audio),
                    "DIVE_ASR_BACKEND": "openai-audio",
                    "DIVE_ASR_URL": mock_url,
                    "DIVE_ASR_MODEL": "whisper-large-v3-turbo",
                    "DIVE_ASR_API_KEY": "test-cloud-token",
                },
                context_vocab=vocab_str,
            )
            segs4 = (pay4 or {}).get("segments", [])
            got4 = " ".join(s.get("repaired_asr", "") for s in segs4).strip()
            report["suite_d_cloud_and_fallback"]["D4_zero_local_assets_cloud_voice"] = {
                "passed": rc4 == 0 and "Shipped" in got4,
                "rc": rc4,
                "vad_backend": (pay4 or {}).get("vad_backend", "unknown"),
                "text": got4,
                "err": err4[:200] if rc4 != 0 else "",
            }
        finally:
            srv.shutdown()

        if args.json_out:
            Path(args.json_out).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
