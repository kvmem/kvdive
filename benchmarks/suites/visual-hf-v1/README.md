# `visual-hf-v1` — High-Frequency Multi-Step Pure-Visual Benchmark

## Purpose & Frozen Protocol

`visual-hf-v1` measures KV-Dive's speed, KV-cache reuse, and visual accuracy on **multi-step high-frequency pure-visual GUI tasks** where AT-SPI2 / UIA exposes zero clickable child controls.

### Experimental Claim & Falsifiable Prediction

- **Claim**: High-frequency pure-visual operations in KV-Dive are currently bottlenecked by in-turn screenshot pruning invalidating KVMem prefix reuse, uncached 1:1 visual refine sub-calls, 500 ms whole-window settle polls, redundant JPEG codecs, and serial action-then-screenshot roundtrips.
- **Prediction**: Fixing these bottlenecks (append-only in-turn vision history, skipping redundant refine / pinning `dive-vision`, fast local-diff settle + single-pass JPEG + pipelined `vision_preencode` + compact visual feedback, and compound click+type) will:
  1. Reduce total suite wall time by **>= 35%** and mean per-step latency on multi-step visual tasks.
  2. Increase aggregate KVMem prefix reuse rate (`reused / prompt_tokens`) across multi-image turns and cut cache-miss (`reused == 0`) LLM calls by **>= 60%**.
  3. Preserve or improve end-to-end task pass rate (`upgraded_pass >= baseline_pass`).
- **Falsification**: If wall time improves < 20%, or if append-only vision history degrades pass rate due to stale-frame coordinate confusion, the optimization must be diagnosed and revised rather than claimed.

### Strict Rules (Frozen)

- **Zero shortcuts**: `DIVE_SHELL=0`, `DIVE_FILES=0`, 100% local model (`Qwen4-35B-A3B` via KVMem `127.0.0.1:18200`), real Firefox on Linux X11 (`DISPLAY=:1`).
- **Zero AT-SPI2 / DOM controls**: Every interactive surface in all 6 tasks is rendered onto a single HTML5 `<canvas>` element with zero DOM `<button>`, `<input>`, or accessible labels.
- **Zero coordinate leakage**: Prompts describe only visible UI intent in plain language — never pixel or normalized `(x, y)` coordinates.
- **Deterministic execution-grounded grading**: Each canvas app posts its live internal state to a local loopback HTTP oracle (`POST /__state/<task_id>`). Grading is 100% programmatic.
- **Full KVMem telemetry attribution**: Before and after each task, the runner snapshots `GET http://127.0.0.1:18200/metrics?requests=all` and diffs requests by unique request `id`, recording exact `llm_calls`, `refine_calls`, `cache_miss_calls`, `prompt_tokens`, `reused_tokens`, `kv_reuse_rate`, `llm_ms`, `non_llm_ms`, and `mean_expert_hit_rate`.

## Task Inventory (6 Tasks, ~35–45 Visual Actions Total)

| ID | Pattern | Expected Actions | Ground-Truth Oracle |
|---|---|---|---|
| `T1_canvas_flowchart` | Tool pick + canvas typing + multi-click badge cycle | Select `Text (A)`, click Box 3, type `Ship` + Enter, click `Status: Draft` twice -> `Ready` | `"ship"` placed inside Box 3 AND `status == "Ready"` |
| `T2_dynamic_studio_palette` | 6-step dynamic-reveal studio toolbar & inspector | `Layers` tab -> hide `Overlay` eye -> `Brush` tool -> `Blue` swatch -> `24px` -> `Apply Brush` | `overlayHidden && tool=="brush" && color=="blue" && brushSize==24 && applied` |
| `T3_kanban_multi_drag` | 3-card spatial drag-and-drop board | Drag `API` -> `Done`, `UI` -> `In Progress`, `QA` -> `Review` | All 3 card centers inside target column rects |
| `T4_scroll_feed_hunt` | Multi-step canvas wheel scroll + visual search + click | Scroll 12-card visual feed to find gold-star `Card #09` -> click `Approve #09` | `approvedCard == 9` |
| `T5_mixer_sliders_toggles` | Closed-loop slider calibration + 3 switches + Save | `Brightness` ~75 (`67..83`), `Contrast` ~30 (`22..38`), `HDR` ON, `Denoise` OFF, `Save Preset` | All values/toggles within spec AND `saved == true` |
| `T6_wizard_chain_4step` | 4-step shifting-position modal wizard (7 clicks) | `PNG` -> `Next` -> `2x` -> `Next` -> check `Include Background` -> `Next` -> `Export Now` | `exported && format=="PNG" && scale=="2x" && includeBg` |

## Usage

```bash
# 1. Fixture smoke check (verifies all 6 apps launch cleanly & fail unmodified)
python3 benchmarks/suites/visual-hf-v1/run.py --fixture-smoke

# 2. Run frozen baseline BEFORE optimizations
python3 benchmarks/suites/visual-hf-v1/run.py --label baseline-d40be1c

# 3. Run upgraded build AFTER optimizations
python3 benchmarks/suites/visual-hf-v1/run.py --label upgraded-v1

# 4. Paired comparison
python3 benchmarks/suites/visual-hf-v1/run.py --compare \
  benchmarks/results/visual-hf-v1-baseline-d40be1c.json \
  benchmarks/results/visual-hf-v1-upgraded-v1.json
```
