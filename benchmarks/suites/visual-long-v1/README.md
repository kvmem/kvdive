# `visual-long-v1` — Long-Horizon Multi-Turn Pure-Visual Benchmark

A frozen, 100% deterministically graded, zero-LLM-judge Linux X11 visual benchmark testing **long-horizon visual creation, cross-window visual memory, and extended multi-turn visual game loops** where AT-SPI2 / DOM exposes zero interactive controls.

## Task Inventory (5 Tasks, 2–3 Persistent Turns Each)

| ID | Category | Turns | Horizon | What It Stress-Tests | Deterministic Oracle |
|---|---|---|---|---|---|
| `L1_arch_canvas_studio` | Canvas Creation | 2 | ~16–26 steps | Reading an on-canvas spec card, recoloring an existing node, creating + typing a new node, adding 2 directed arrows, row alignment, and export | Exact 4 nodes (`Client/Blue`, `Gateway/Green`, `Cache/Amber`, `DB/Purple`), all 3 directed edges, `aligned=True`, `exported=True` |
| `L2_cross_window_visual_ops` | Cross-Window | 2 | ~18–28 steps | Real **two-window** X11 workflow: scroll a pure-`<canvas>` telemetry board (`Metrics Board`) across 2 sections, switch to a separate window (`Ops Console`), configure region + 2 sliders + mode + 3 toggles + apply | `boardScroll >= 350`, `region=Tokyo`, `qps=75±6`, `retry=30±6`, `alertMode=Strict`, `autoScale=True`, `canary=True`, `debugDump=False`, `applied=True` |
| `L3_2048_128_endurance` | Endurance Game | up to 3 | ~45–75 steps | Deterministic seeded 2048 pushing to **`maxTile >= 128`** across persistent turns in one `AgentSession`, crossing the 28-frame visual window & 32K context compaction boundary | `maxTile >= 128` (or `score >= 1000`) and `moves >= 20` |
| `L4_sungarden_3wave_td` | Real-Time TD | up to 2 | ~20–38 steps | 3-wave, 3-lane real-time Tower Defense (5 zombies, falling `+50` suns for `reanchor_point` servoing, Peashooter/Repeater planting, optional `Fast Forward 2x`) | `won=True`, `breached=False`, `killed=5/5`, `plants >= 3`, `lanesDefended=3/3` |
| `L5_sokoban_3stage_puzzle` | Spatial Puzzle | up to 2 | ~20–40 steps | 3-stage pure-`<canvas>` Sokoban (BFS-verified solvable stages 1–3) with `Undo (Z)` / `Reset (R)` recovery from corner deadlocks | `stagesCleared >= 2` (Stage 3 full clear tracked) |

## Usage

```bash
# 1. Verifier unit tests + exact BFS solvability proofs for all 3 Sokoban stages
python3 benchmarks/suites/visual-long-v1/run.py --verifier-self-test

# 2. Live X11 fixture smoke check (verifies init=FAIL on all 5 tasks)
DISPLAY=:1 python3 benchmarks/suites/visual-long-v1/run.py --fixture-smoke

# 3. Full run on a Linux X11 host
DISPLAY=:1 python3 benchmarks/suites/visual-long-v1/run.py \
  --bin "$HOME/kvdive-runtime/kv-dive" \
  --kvmem-url http://127.0.0.1:18200 \
  --label baseline
```
