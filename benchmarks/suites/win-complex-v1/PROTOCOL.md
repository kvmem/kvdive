# Frozen Evaluation Protocol — `win-complex-v1` & Windows KVMem Optimization

> **Protocol status**: FROZEN prior to running baseline or any candidate experiment (`2026-12-27`).
> Any change to task prompts, fixtures, timeouts, or oracle grading requires bumping the suite version (`win-complex-v2`) and labeling earlier runs as out-of-protocol.

## 1. Claims & Falsifiable Predictions

1. **Capability Claim (Harder Windows Computer Use)**:
   - On realistic Windows 11 multi-app, multi-window, long-horizon, long-context visual, and fault-recovery tasks (`win-complex-v1`, 6 deterministic tasks, zero LLM-as-judge), KV-Dive (`feat/win-experience-v2 @ 1ec22b3`) running purely against local Windows KVMem (`Qwen4-35B-A3B-UD-Q4_K_M`, `DIVE_WORKER=0`, `DIVE_SHELL=0`) will expose non-saturated capability and latency bottlenecks rather than trivial 100% saturation.
   - **Falsification**: If baseline scores 6/6 in <120 s with 0 failures and 0 retries, the suite is too easy and must be upgraded before drawing conclusions.
2. **Inference-Engine Optimization Claim (Variable-Isolated Paired Gains)**:
   - Profiling live local `:18200` `/metrics` revealed four concrete latency/memory bottlenecks:
     - `kvmem.rs` injects `kv_pin: true` on every interactive turn, bypassing `duplex.py` `::turn` isolation (`pinned_hits = 0`), and `warm_lane()` suffers 100% cold miss on repeated startups (`9.8–14 s`) while warming unused `dive-compact`.
     - Consecutive agent turns and `overlay.rs` refine calls (`851` tok, `strata_checkpoint: false`) still incur `kvmem_checkpoint_ms = 25–144 ms` and drop from `own/continuation` (`0.2 ms`) to `shared/snapshot` (`40–142 ms` restore + re-prefill).
     - `start-kvmem-duplex-gpuvision.ps1` allocates `--context 524288 --sink 10240 --host-mib 4096 --budget 32768 --reserve 4096 --vision-tokens 1024` on an 8 GB VRAM / 31.4 GB RAM laptop hosting a 32.77 GB Q4_K_M model, leaving `1.4–1.7 GB` free OS RAM (`Memory Compression > 2 GB`) and shrinking `expert_cache` to `2,095 MiB` when vision starts (`hit_rate` collapses `72% -> 11–36%`, `prefill_compute_ms = 1.8–2.3 s` per visual step).
     - `strata-poly.exe 0.1.66` built-in Blackwell SM120 / prefill / KVMem knobs (`--context`, `--host-mib`, `--sink`, `--budget`, `--mtp-drafts 3`, `STRATA_POLY_*`, `KVMEM_POLY_*`, `--vision-tokens`, `strata_checkpoint`) are uncalibrated under multi-window/long-context Windows workloads.
   - **Falsifiable Prediction**: Isolated optimizations across (a) KVMem startup/memory/SM120 runtime configuration, (b) Python `polystrata/serve` + `duplex.py` co-design fixes, and (c) `kv-client` / `kv-core` KV-pin / prompt / continuation alignment will reduce median per-step wall latency and/or total suite wall time on `win-complex-v1` by **≥15%** (and micro-benchmark warm visual-step latency by **≥15%** across `n=3` repeats) **without** decreasing task pass rate or violating hardware safety redlines.
   - **Falsification**: Any candidate that drops pass rate, raises `kvmem_errors > 0`, drops `min_free_ram_mb < 500`, drops `min_free_vram_mb < 400`, leaves `orphans > 0`, or improves latency by `<5%` (within run-to-run noise) is **rejected** and rolled back.

## 2. Benchmark Suite & Data Independence (`win-complex-v1`)

Six procedural, zero-PII, offline-reproducible Windows 11 Session 1 tasks covering five complexity axes:

| ID | Axis | Apps / Windows | Turns | Per-Turn Budget | Deterministic Oracle |
|---|---|---|---|---|---|
| `W1_arch_canvas_studio` | Long-horizon `<canvas>` creation + typing | Chrome (`--app=`, pure `<canvas>`) | 2 | 130 s | 4 exact labeled/colored nodes (`Client/Blue`, `Gateway/Green`, `Cache/Amber`, `DB/Purple`), 3 directed edges, `aligned=True`, `exported=True` |
| `W2_cross_window_visual_ops` | Real 2-window cross-app visual memory | 2 separate Chrome `--app=` windows (`Metrics Board` + `Ops Console`) | 2 | 140 s | `boardScroll >= 350`, `region=Tokyo`, `qps=75±6`, `retry=30±6`, `alertMode=Strict`, `autoScale=True`, `canary=True`, `debugDump=False`, `applied=True` |
| `W3_multi_app_explorer_web_notepad` | Real 3-app Windows native + browser chain | File Explorer (`release_brief.txt` selected) + Win11 Notepad (`release_summary.txt`) + Chrome (`Release Portal`) | 2 | 150 s | Disk `release_summary.txt` has `REL-2026-409`, `OPS-774`, `v2.14.8`, `0.42%`, `已核对`; Chrome portal oracle has `ticket=REL-2026-409`, `note` contains `Verified`, `approved=True` |
| `W4_fault_recovery_modal_and_retry` | Unexpected blocking modal + bad defaults + transient failure retry | Chrome (`--app=`, pure `<canvas>` Ops Wizard with 3 injected faults) | 2 | 140 s | `modalDismissed=True`, `env=Production`, `replicas=4`, `dryRun=False`, `syncRetried=True`, `deployed=True` |
| `W5_2048_128_long_context` | Long-context visual endurance (>20–30 frames, >20K KV tokens) | Chrome (`--app=`, deterministic seeded 2048) | up to 3 | 130 s | `(maxTile >= 128 or score >= 1000) and moves >= 20` |
| `W6_sungarden_3wave_td` | Real-time 3-lane moving-target servoing & latency pressure | Chrome (`--app=`, 3-wave 3-lane TD, calibrated zombie speeds `10.5/9.5/9.5/9.5/9.0 px/s`) | up to 2 | 130 s | `won=True`, `breached=False`, `killed=5/5`, `plants >= 3`, `lanesDefended=3/3` |

- **Leakage & Hygiene Controls**: Zero personal paths/names, zero external network calls, zero LLM-as-judge, fresh isolated `%TEMP%\kvdive-win-complex-v1-*` sandbox & Chrome `--user-data-dir` per task, full process-tree teardown + Explorer COM close + orphan audit after every task.
- **Pre-run Validation Gates**:
  1. `python run.py --verifier-self-test` must pass 100% (proving initial/partial states FAIL and oracle states PASS for all 6 tasks).
  2. `python run.py --fixture-smoke` live in Windows Session 1 must pass 6/6 (`init=FAIL`, all windows spawn & focus cleanly, `orphans=0`).

## 3. Frozen Baseline Definition

- **Host**: Windows 11 test laptop (Intel Core Ultra 9 285H 16C, 31.43 GB RAM, NVIDIA GeForce RTX 5060 Laptop 8,151 MiB VRAM).
- **KV-Dive Binary**: `%LOCALAPPDATA%\kvdive\target\release\kv-dive.exe` built from `feat/win-experience-v2 @ 1ec22b3` (`scratch @ 984e9d0`).
- **Eval Runtime Env**: `DIVE_WORKER=0`, `DIVE_SHELL=0`, `DIVE_KVMEM_URL=http://127.0.0.1:18200`, `DIVE_CONFIRM_GATE=0` (benchmark mode; safety gate tested separately in unit/integration tests), live `KV-Dive-Interactive` stopped before eval so zero HUD/mic/KVMem contention occurs.
- **KVMem Server Baseline**: Stock `KVMem-Duplex-GPU` (`start-kvmem-duplex-gpuvision.ps1` unmodified, `strata-poly.exe 0.1.66`, `Qwen4-35B-A3B-UD-Q4_K_M`, `--context 524288 --budget 32768 --reserve 4096 --sink 10240 --host-mib 4096 --mtp-drafts 2 --vision-tokens 1024 --vision-device gpu --vision-elastic --vision-elastic-mib 384 --vision-idle-s 120`).

## 4. Metrics & Statistical Plan

- **End-to-End (`win-complex-v1`)**:
  - Accuracy: `passed / 6`, Wilson 95% CI, exact two-sided McNemar $p$-value on paired baseline vs candidate runs, plus per-task clean pass (`passed and kvmem_errors == 0`).
  - Latency & Inference Breakdown (from KVMem `/metrics?requests=all` exact ID diff):
    - Total / median / P90 task wall time (`wall_ms`), first-turn `ttfa_ms`, total `steps`, `wall_ms_per_step`, `llm_ms_per_step`, `non_llm_ms_per_step`.
    - Per-call `prefill_compute_ms`, `decode_ms`, `decode_tok_s`, `kvmem_ms`, `kvmem_restore_ms`, `kvmem_checkpoint_ms`, `kv_reuse_rate`, `mean_expert_hit_rate`, `cache_miss_calls`, `refine_calls`, `snapshot_fallbacks` (`restore_path == "snapshot"`), `max_prompt_tokens`, `kvmem_errors`.
  - Hardware Safety: `min_free_ram_mb`, `min_free_vram_mb`, `max_strata_ws_mb`, `orphans`.
  - Note on sample size (`N = 6` tasks): single task weight is `16.7 pp` (Wilson CI ~`±30 pp`). Accuracy parity is treated as a **regression guard**, not a statistical claim of accuracy improvement; latency claims are backed by **both** paired per-step distributions across `~80–160` LLM calls in `win-complex-v1` **and** `n = 3` deterministic repeats in `kvmem_microbench.py` (reporting median & min–max / IQR).
- **Deterministic Inference Micro-Benchmark (`kvmem_microbench.py`, `n = 3` repeats per config)**:
  - `M1_cold_8k`: Cold 8,200-token system+tools prefill (`prompt_ms`, `prefill_compute_ms`, `hit_rate`).
  - `M2_warm_text_5step`: 5 sequential +160-token text turns (`own/continuation` ratio, median `prompt_ms`, `decode_tok_s`, `kvmem_ms`).
  - `M3_warm_vision_6step`: 6 sequential `1024×576` synthetic UI screenshot turns (9K → 15K tokens; median `prefill_compute_ms`, `decode_tok_s`, `kvmem_ms`, `kv_reuse_rate`, `mean_expert_hit_rate`).
  - `M4_refine_interleave`: Interleaved `strata_checkpoint: false` 520px crop call + immediate next main-session continuation (measures refine latency & whether main session falls back to `snapshot`).
  - `M5_ram_vram`: Peak `strata-poly` WorkingSet/Private RAM, `min_free_ram_mb`, `min_free_vram_mb`, `expert_slots`.

## 5. Variable-Isolated Optimization Plan, Failure Tree & Rollback

1. **Variable Isolation Rule**: Each candidate config (`opt-A`, `opt-B`, `opt-C`, ...) changes **one cohesive mechanism**, is screened first on `kvmem_microbench.py` (`n=3`), and promising winners are validated end-to-end on the frozen `win-complex-v1` (and combined only after confirming individual gains).
2. **Candidate Mechanisms (Ranked by Baseline Profiling)**:
   - **Track 1 — KVMem Runtime & Memory Layout (`strata-poly.exe 0.1.66` flags/env)**:
     - Trim `--context` (`524288 -> 65536`), `--host-mib` (`4096 -> 1536/2048` to relieve 31.4 GB RAM paging & Memory Compression), `--sink` (`10240 -> 2048`/auto), `--budget`/`--reserve` (`32768/4096 -> 24576/2048` or `28672/2048`), `--vision-elastic-mib` & `--vision-tokens` (`1024 -> 768` check), isolated `--mtp-drafts 3` (without `--hc-fp8`/`--draft-screen`), and SM120 / prefill env knobs (`STRATA_POLY_*`, `KVMEM_POLY_INPLACE_D2D`, `KVMEM_POLY_PREFILL_CHECKPOINT_INTERVAL`, `--vram-pool`).
   - **Track 2 — KVMem Serve + KV-Dive Client Co-Design (`duplex.py` / `server.py` / `kv-client` / `kv-core`)**:
     - Fix `kvmem.rs:1127` unconditional `kv_pin: true` on interactive turns (restore `::turn` isolation & pinned anchor hits).
     - Fix `warm_lane()` cold-miss & skip unused `dive-compact` warmup in unified agent mode.
     - Diagnose & fix `generated_history` `snapshot` fallbacks on tool calls (`send_keys`/`paste_text`) and `strata_checkpoint: false` checkpoint overhead on one-shot probes.
     - Audit `dive-agent` 8,667-token system+tools prefix bloat and visual frame budgeting where lossless.
3. **Failure Decision Tree**:
   - If a task fails due to fixture/harness bug → fix fixture before declaring baseline (or bump to `win-complex-v2`).
   - If a task fails due to genuine agent/model weakness → log root cause honestly in failure taxonomy; do NOT add task-specific hardcoding or app-name hacks.
   - If an optimization regresses accuracy, increases `kvmem_errors`, breaches RAM/VRAM redlines, or fails to beat noise (`<5%`) → log the negative result transparently in the summary table and roll back.
4. **Rollback Guarantee**:
   - Original `start-kvmem-duplex-gpuvision.ps1`, `duplex.py`, `server.py`, and `restore-kvmem-stock.ps1` are backed up with `.bak-baseline-20261227` BEFORE any edit, with a 1-command rollback script `rollback-kvmem-baseline.ps1` verified live.
   - All KV-Dive code changes stay on local branch `feat/win-experience-v2` (or local experiment commits) with zero `git push` until reviewed.
