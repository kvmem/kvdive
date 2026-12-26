# `visual-games-v1` — Deterministic High-Frequency Visual Games Benchmark

## Purpose & Frozen Protocol

`visual-games-v1` stress-tests KV-Dive's **agent harness** and **KVMem local inference engine** (`Qwen4-35B-A3B`) on **5 deterministic, pure-`<canvas>` visual games** where AT-SPI2 / UIA exposes zero clickable child controls and every game requires closed-loop multi-step perception, spatial/rule reasoning, or real-time motion tracking.

### Experimental Claim & Falsifiable Prediction

- **Claim**: High-frequency interactive visual games expose three failure modes that shorter 6–9 step GUI benchmarks miss:
  1. **Long-horizon vision KV budget wall**: Appending ≥10–13 live screenshots overflows KVMem's mandatory block budget (`--kvmem-budget 8192` = 256 blocks) and triggers `InvalidPlan` aborts, while SSE clients that ignore error chunks silently misreport the crash.
  2. **Keyboard-driven visual loop gaps**: `send_keys` fails on bare key names (e.g. `"ArrowLeft"` falling back to X11 clipboard paste), lacks post-key `auto_screenshot` on visual windows, burns 240 ms per keystroke polling unchanged titles, and allows `Tab`-focus loops to bypass repeat detection.
  3. **Spatial micro-drift loops & 2D geometric deduction**: Repeated `visual_changed=false` clicks shifting by 5–20 units bypass exact-signature repeat checks.
- **Prediction**: Fixing SSE error handling + safe vision compaction, upgrading `send_keys` for visual/keyboard loops, and adding neighborhood noop + focus-cycle guards will:
  1. Eliminate silent KVMem engine crashes (`total_kvmem_errors == 0`) on 14+ frame tasks (`G5_target_relay_14`) and preserve clean completion on `G1`–`G4`.
  2. Flip `G2_2048_keyboard_loop` and `G5_target_relay_14` from FAIL to PASS while maintaining or improving `G3_sungarden_td_moving` speed and `reanchor_point` hit rate.
  3. Keep `visual-hf-v1` pass rate and latency regressed by 0%.
- **Falsification**: If `G5_target_relay_14` still triggers KVMem errors or suffers >2× prefill latency blowup, or if `G2_2048_keyboard_loop` still records 0 valid board moves or drops KV reuse below 85%, the fix is incomplete and must be diagnosed.

### Strict Rules (Frozen)

- **Zero shortcuts**: `DIVE_SHELL=0`, `DIVE_FILES=0`, `DIVE_CONFIRM_GATE=0`, 100% local `Qwen4-35B-A3B` via KVMem (`127.0.0.1:18200`), real Firefox on Linux X11 (`DISPLAY=:1`).
- **Zero AT-SPI2 / DOM controls**: Every game renders 100% onto a single `<canvas>` element; zero DOM controls, zero accessible labels.
- **100% deterministic & reproducible**: Fixed mine layout (`G1`), seeded PRNG (`G2`, `seed=42`), deterministic zombie/sun kinematics (`G3`), fixed 2-layer Mahjong pyramid (`G4`), and deterministic 14-target relay sequence (`G5`).
- **Execution-grounded programmatic grading**: Each canvas posts live state to `POST /__state/<task_id>`. No LLM judge or fragile OCR grading.
- **Full KVMem + Harness telemetry**: Captures both KVMem `/metrics` request deltas (including `kvmem_error_calls`, `big_reprefill_calls`, `max_prompt_tokens`, `kv_reuse_rate`, `mean_expert_hit_rate`) and `kv-dive` stderr (`reanchor_hits`, tool-call trace). Reports both **oracle pass** (`passed`) and **engine-clean pass** (`clean_passed = pass and kvmem_error_calls == 0`).

## Task Inventory (5 Deterministic Games)

| ID | Game & Core Stress Axis | Primary Harness / Engine Targets | Ground-Truth Oracle |
|---|---|---|---|
| `G1_minesweeper_8x8` | 8×8 Deterministic Minesweeper (left dig + right flag) | 2D grid deduction, right-click flagging, micro-drift noop guard | `!exploded && flagsCorrect >= 2 && flagsWrong == 0 && deducedSafeRevealed >= 1` |
| `G2_2048_keyboard_loop` | Seeded `2048` (`seed=42`) | Keyboard+vision closed loop (`send_keys` arrow keys, keyboard `auto_screenshot`, fast settle, Tab-cycle guard), 15–25 step KV continuation | `(score >= 120 or maxTile >= 32) && moves >= 6 && blockedMoves <= moves` |
| `G3_sungarden_td_moving` | Slow-motion 3-lane Tower Defense (`SunGarden Defense`) | Real-time moving target visual servoing (`reanchor_point`), card select + lane plant, victory stop | `won && zombiesDefeated == 2 && !breached && sunsCollected >= 2 && plantsPlaced >= 2` |
| `G4_mahjong_tile_match` | 2-Layer Solitaire Mahjong (`Mahjong Match`) | Pure graphic pattern matching + left/right/top occlusion constraints (hard VLM reasoning headroom) | `pairsCleared >= 3` |
| `G5_target_relay_14` | 14-Step Sequential Moving Target Relay | Forced ≥14 sequential vision frames crossing KVMem `budget=256` / `DIVE_VISION_WINDOW_MAX`, zero `mandatory_trim` crash, frame 1→14 latency curve | `completed && hits >= 14` |

## Usage

```bash
# 1. Local verifier unit tests (no display required)
python3 benchmarks/suites/visual-games-v1/run.py --verifier-self-test

# 2. Fixture smoke check on Linux X11 (verifies all 5 canvases launch, post state, fail unmodified)
python3 benchmarks/suites/visual-games-v1/run.py --fixture-smoke

# 3. Run frozen baseline BEFORE fixes
python3 benchmarks/suites/visual-games-v1/run.py --label baseline-4845ac7

# 4. Run upgraded build AFTER fixes
python3 benchmarks/suites/visual-games-v1/run.py --label upgraded-v1

# 5. Paired comparison
python3 benchmarks/suites/visual-games-v1/run.py --compare \
  benchmarks/results/visual-games-v1-baseline-4845ac7.json \
  benchmarks/results/visual-games-v1-upgraded-v1.json
```
