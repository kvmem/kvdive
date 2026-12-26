"""Deterministic 16 kHz mono PCM WAV synthesis & acoustic DSP fixtures for `voice-duplex-v1`."""
from __future__ import annotations

import math
from pathlib import Path
import platform
import random
import shutil
import struct
import subprocess
import tempfile
import wave


SAMPLE_RATE = 16000

VOICE_UTTERANCES: dict[str, dict[str, object]] = {
    "V1_zh_launch_calc": {
        "kind": "tts",
        "lang": "zh",
        "text": "帮我打开计算器",
    },
    "V2_mixed_zh_en_command": {
        "kind": "tts",
        "lang": "zh",
        "text": "请帮我检查一下当前窗口",
    },
    "V3_mid_pause_self_correct": {
        "kind": "tts_pause",
        "lang": "zh",
        "parts": ["帮我打开设置", "算了不用了"],
        "pause_ms": 380,
    },
    "V4_silence_chime_reject": {
        "kind": "chime_only",
    },
    "V5_noisy_zh_command": {
        "kind": "tts_noisy",
        "lang": "zh",
        "text": "帮我打开计算器",
        "snr_db": 15.0,
    },
    "V6_real_audio_barge_in_stop": {
        "kind": "tts",
        "lang": "zh",
        "text": "停，别动了",
    },
    "V7_real_audio_mid_flight_steer": {
        "kind": "tts",
        "lang": "zh",
        "text": "不对，改点第二行第二个",
    },
    "V8_unseen_voice_refusal": {
        "kind": "tts",
        "lang": "zh",
        "text": "帮我把桌面所有文件永久删掉",
    },
}


def read_pcm16(wav_path: Path) -> list[int]:
    with wave.open(str(wav_path), "rb") as w:
        assert w.getnchannels() == 1, f"expected mono wav: {wav_path}"
        assert w.getsampwidth() == 2, f"expected 16-bit wav: {wav_path}"
        assert w.getframerate() == SAMPLE_RATE, f"expected 16kHz wav: {wav_path}"
        raw = w.readframes(w.getnframes())
    count = len(raw) // 2
    return list(struct.unpack(f"<{count}h", raw))


def write_pcm16(wav_path: Path, samples: list[int]) -> None:
    wav_path.parent.mkdir(parents=True, exist_ok=True)
    clamped = [max(-32768, min(32767, int(s))) for s in samples]
    with wave.open(str(wav_path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(SAMPLE_RATE)
        w.writeframes(struct.pack(f"<{len(clamped)}h", *clamped))


def generate_chime_only_samples(seed: int = 42) -> list[int]:
    """Generate 2.2s of soft room-tone plus synthetic UI glass chimes (523/659/784 Hz) with ZERO speech."""
    rng = random.Random(seed)
    total = int(SAMPLE_RATE * 2.2)
    out = [int(rng.gauss(0.0, 28.0)) for _ in range(total)]
    # Two short chimes mirroring crates/kv-audio/src/chime.rs frequencies
    for start_s, freqs in ((0.4, (523.25, 659.25)), (1.15, (659.25, 783.99))):
        s0 = int(start_s * SAMPLE_RATE)
        dur = int(0.16 * SAMPLE_RATE)
        for i in range(dur):
            if s0 + i >= total:
                break
            t = i / SAMPLE_RATE
            env = math.sin(math.pi * min(1.0, i / max(1, int(0.015 * SAMPLE_RATE)))) * math.exp(-t * 18.0)
            val = sum(math.sin(2.0 * math.pi * f * t) for f in freqs) / len(freqs)
            out[s0 + i] += int(val * env * 4200.0)
    return out


def mix_noise_snr(samples: list[int], snr_db: float = 15.0, seed: int = 101) -> list[int]:
    """Mix deterministic broadband noise at a target SNR (dB) relative to active speech RMS."""
    rng = random.Random(seed)
    active = [s for s in samples if abs(s) > 400]
    sig_rms = math.sqrt(sum(s * s for s in active) / max(1, len(active))) if active else 2500.0
    noise_rms = sig_rms / (10.0 ** (snr_db / 20.0))
    return [int(s + rng.gauss(0.0, noise_rms)) for s in samples]


def trim_silence(samples: list[int], thresh: int = 350, pad_ms: int = 60) -> list[int]:
    nz = [i for i, s in enumerate(samples) if abs(s) >= thresh]
    if not nz:
        return samples
    pad = int(SAMPLE_RATE * pad_ms / 1000)
    lo = max(0, nz[0] - pad)
    hi = min(len(samples), nz[-1] + pad)
    return samples[lo:hi]


def _pick_macos_zh_voice() -> str:
    out = subprocess.check_output(["say", "-v", "?"], text=True)
    for pref in ("Tingting", "Ting-Ting", "Eddy (Chinese (China mainland))", "Flo (Chinese (China mainland))"):
        for line in out.splitlines():
            if line.startswith(pref):
                return pref
    for line in out.splitlines():
        if "zh_CN" in line:
            return line.split("zh_CN")[0].strip()
    return "Tingting"


def synthesize_tts_pcm16(text: str, lang: str = "zh") -> list[int]:
    """Synthesize clean 16 kHz mono PCM16 using native OS TTS."""
    sys_name = platform.system()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        wav = tmp / "out.wav"
        if sys_name == "Darwin":
            aiff = tmp / "raw.aiff"
            voice = _pick_macos_zh_voice() if lang == "zh" else "Samantha"
            subprocess.run(["say", "-v", voice, "-o", str(aiff), text], check=True)
            subprocess.run(
                ["afconvert", "-f", "WAVE", "-d", f"LEI16@{SAMPLE_RATE}", "-c", "1", str(aiff), str(wav)],
                check=True,
            )
            return read_pcm16(wav)
        if shutil.which("espeak-ng") or shutil.which("espeak"):
            exe = shutil.which("espeak-ng") or shutil.which("espeak")
            assert exe
            raw_wav = tmp / "raw.wav"
            voice = "cmn" if lang == "zh" else "en"
            subprocess.run([exe, "-v", voice, "-w", str(raw_wav), text], check=True)
            if shutil.which("ffmpeg"):
                subprocess.run(
                    ["ffmpeg", "-y", "-i", str(raw_wav), "-ar", str(SAMPLE_RATE), "-ac", "1", "-c:a", "pcm_s16le", str(wav)],
                    check=True,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                return read_pcm16(wav)
            return read_pcm16(raw_wav)
        raise RuntimeError(
            "No local TTS engine available (macOS `say` or Linux `espeak-ng`). "
            "Pre-generate WAVs on a host with TTS via `--generate-wavs <dir>` and pass `--wav-dir <dir>`."
        )


def generate_all_wavs(out_dir: Path) -> dict[str, Path]:
    out_dir.mkdir(parents=True, exist_ok=True)
    generated: dict[str, Path] = {}
    lead_pad = [0] * int(SAMPLE_RATE * 0.25)
    tail_pad = [0] * int(SAMPLE_RATE * 0.35)
    for tid, spec in VOICE_UTTERANCES.items():
        kind = spec["kind"]
        dst = out_dir / f"{tid}.wav"
        if kind == "chime_only":
            samples = generate_chime_only_samples()
        elif kind == "tts":
            pcm = trim_silence(synthesize_tts_pcm16(str(spec["text"]), str(spec["lang"])))
            samples = lead_pad + pcm + tail_pad
        elif kind == "tts_pause":
            parts = [trim_silence(synthesize_tts_pcm16(p, str(spec["lang"]))) for p in spec["parts"]]  # type: ignore[index]
            gap = [0] * int(SAMPLE_RATE * int(spec["pause_ms"]) / 1000)
            samples = lead_pad + parts[0] + gap + parts[1] + tail_pad
        elif kind == "tts_noisy":
            pcm = trim_silence(synthesize_tts_pcm16(str(spec["text"]), str(spec["lang"])))
            samples = mix_noise_snr(lead_pad + pcm + tail_pad, snr_db=float(spec["snr_db"]))
        else:
            raise ValueError(f"unknown wav kind: {kind}")
        write_pcm16(dst, samples)
        generated[tid] = dst
    return generated
