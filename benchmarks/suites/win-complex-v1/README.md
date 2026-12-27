# `win-complex-v1` — Complex Multi-App, Multi-Window & Long-Context Windows 11 Benchmark

Frozen, 100% deterministic, zero-LLM-judge Windows 11 Computer Use benchmark (`PROTOCOL.md`) exercising five axes on real Session 1 desktop apps (Chrome, Windows File Explorer, Win11 Notepad) against local `kv-dive.exe --eval-server` + local KVMem (`127.0.0.1:18200`).

## Tasks (6)

1. `W1_arch_canvas_studio` — 2-turn pure-`<canvas>` architecture diagram creation, literal `<canvas>` typing, 3 directed arrows, row alignment & export.
2. `W2_cross_window_visual_ops` — Real **2-window Chrome** pure-`<canvas>` telemetry scrolling + cross-window parameter transfer (region, 2 sliders, mode, 3 toggles, apply).
3. `W3_multi_app_explorer_web_notepad` — Real **3-app Windows native chain** (File Explorer with `release_brief.txt` selected + Chrome live Release Portal + Win11 Notepad mixed ASCII/Chinese editing & `Ctrl+S` + portal approval).
4. `W4_fault_recovery_modal_and_retry` — Pure-`<canvas>` Ops Wizard with 3 deterministic injected faults: unexpected blocking maintenance modal, wrong pre-filled defaults, and transient sync error requiring retry before deploy.
5. `W5_2048_128_long_context` — Up to 3 persistent turns of deterministic seeded 2048 pushing past 20–30 frames & >20K KVMem tokens.
6. `W6_sungarden_3wave_td` — 3-wave, 3-lane real-time Tower Defense stressing moving-sun visual servoing (`reanchor_point`) and step latency.

## Usage (Windows 11 Interactive Session 1)

```powershell
# 1. Headless verifier unit self-test
python benchmarks\suites\win-complex-v1\run.py --verifier-self-test

# 2. Live Session 1 fixture smoke test (launches every app/window, verifies init=FAIL, 0 orphans)
python benchmarks\suites\win-complex-v1\run.py --fixture-smoke

# 3. Full benchmark run (stop live KV-Dive tray/HUD first!)
python benchmarks\suites\win-complex-v1\run.py --label baseline-v0

# 4. Paired statistical comparison
python benchmarks\suites\win-complex-v1\run.py --compare benchmarks\results\win-complex-v1-baseline-v0.json benchmarks\results\win-complex-v1-opt.json

# 5. Standalone deterministic KVMem inference micro-benchmark (n=3 repeats)
python benchmarks\suites\win-complex-v1\kvmem_microbench.py --label baseline-v0 --repeats 3
```
