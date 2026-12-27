# `win-complex-v1` & Windows KVMem Optimization Results

> Protocol frozen prior to execution in [`PROTOCOL.md`](./PROTOCOL.md).
> Hardware: Windows 11 laptop — Intel Core Ultra 9 285H (16C: 6P+8E+2LPE), 31.43 GB RAM, NVIDIA GeForce RTX 5060 Laptop (8,151 MiB VRAM).
> Model: local `Qwen4-35B-A3B-UD-Q4_K_M` (`32.77 GB` GGUF) served by `strata-poly.exe 0.1.66` on `127.0.0.1:18200`.

---

## 1. End-to-End 3-Way Paired Ablation (`win-complex-v1`, Session 1)

All three runs executed on the frozen 6-task suite (`DIVE_WORKER=0`, `DIVE_SHELL=0`, `DIVE_CONFIRM_GATE=0`, live tray stopped, Windows Task Scheduler `Priority = 4` / `BasePriority = 8`, `0` KVMem errors, `0` leaked orphan processes).

| Run | What Changed | Pass (`N=6`, Wilson 95% CI) | Total Wall | Median Task | P90 Task | Wall / Step | LLM / Call | Prefill / Call | Decode / Call | Decode Med | Snapshots | Pinned Hits (`dive-agent`) | Min Free RAM | Min Free VRAM |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **`baseline-v1`** | Stock `KVMem-Duplex-GPU` + baseline `kv-dive.exe` | **3/6** `[18.8, 81.2]` | `560.44 s` | `108.58 s` | `124.96 s` | `4,670.4 ms` | `3,377.2 ms` | `1,727.5 ms` | `1,521.5 ms` | `79.4 tok/s` | `33` | `0` | `1,292.9 MB` | `1,209 MiB` |
| **`cand1-engine-opt10-p4`** | **Only** Track 1 KVMem engine config (`opt10-p4`) + unmodified baseline client | **3/6** `[18.8, 81.2]` (McNemar `p=1.0`) | `535.49 s` (`-4.5%`) | `79.62 s` (`-26.7%`) | `148.10 s` (`+18.5%`) | `4,284.0 ms` (`-8.3%`) | `3,252.8 ms` (`-3.7%`) | `1,680.5 ms` (`-2.7%`) | `1,408.4 ms` (`-7.4%`) | `84.4 tok/s` (`+6.3%`) | `35` | `0` | `576.2 MB` | `1,081 MiB` |
| **`cand2-engine-plus-codesign`** | `opt10-p4` + Track 2 co-design (`duplex.py` + `kv-client` + `kv-core`) | **3/6** `[18.8, 81.2]` (McNemar `p=1.0`) | **`381.79 s` (`-31.9%`)** | **`55.39 s` (`-49.0%`)** | **`101.57 s` (`-18.7%`)** | **`3,977.0 ms` (`-14.8%`)** | **`2,796.4 ms` (`-17.2%`)** | `1,783.4 ms` (`+3.2%`) | **`858.4 ms` (`-43.6%`)** | **`85.5 tok/s` (`+7.7%`)** | **`27` (`-18.2%`)** | **`104`** | `907.7 MB` | `1,077 MiB` |
| **`cand3-cpp5-v2-client`** | Track #2 (`perf/win-latency-v2 @ 046b34a`: lazy `dive-compact`, tighter `refine`, structural fast-lane bypass, `896px` followup) + Track #3 (Windows `sm_120` 5-patch `strata-poly.exe` + Co-Design v2, `res=1024`, same `Q4_K_M`) | **4/6** `[30.0, 90.3]` (McNemar `p=1.0` vs `cand2`) | `528.72 s` (`183` steps; W5 60-step 3-turn PASS) | `77.69 s` | `180.30 s` | **`2,889.2 ms` (`-27.4%` vs `cand2` / `-38.1%` vs `base`)** | **`2,194.9 ms` (`-21.5%` / `-35.0%`)** | **`1,231.7 ms` (`-30.9%` / `-28.7%`)** | `865.6 ms` (`-43.1%` vs `base`) | **`87.0 tok/s` (`+9.6%`)** | **`11` (`5.6%` of 195 calls)** | **`206`** (`0` evictions) | `837.4 MB` | **`1,235 MiB`** |

### Per-Task Breakdown

| Task | `baseline-v1` | `cand1` (Engine Only) | `cand2` (Engine + Co-Design) | Delta (`cand2` vs `baseline`) |
|---|---|---|---|---|
| `W1_arch_canvas_studio` | FAIL `58.53 s` (14 steps) | FAIL `53.41 s` (14 steps) | FAIL `56.99 s` (15 steps) | `-2.6%` (`ms/step 4181 -> 3799`) |
| `W2_cross_window_visual_ops` | **PASS** `106.95 s` (23 steps) | FAIL `78.87 s` (17 steps) | FAIL `83.31 s` (15 steps) | `-22.1%` (flipped PASS -> FAIL on `EU-West` vs `Tokyo` jitter) |
| `W3_multi_app_explorer_web_notepad` | FAIL `124.96 s` (35 steps) | FAIL `136.59 s` (47 steps) | FAIL `101.57 s` (32 steps) | `-18.7%` (Portal PASS in all 3; Notepad stale-tab save miss) |
| `W4_fault_recovery_modal_and_retry` | **PASS** `39.31 s` (9 steps) | **PASS** `38.16 s` (8 steps) | **PASS** `35.70 s` (8 steps) | `-9.2%` |
| `W5_2048_128_long_context` | **PASS** `110.21 s` (11 steps, 113 moves) | **PASS** `148.10 s` (19 steps, 77 moves) | **PASS** `53.78 s` (11 steps, 121 moves, `98.2 tok/s`) | **`-51.2%`** (eliminated runaway 1024-tok chord loop) |
| `W6_sungarden_3wave_td` | FAIL `120.49 s` (28 steps, 2/5 killed) | **PASS** `80.37 s` (20 steps, 5/5 killed) | **PASS** `50.44 s` (15 steps, 5/5 killed) | **`-58.1%`** (flipped FAIL -> PASS, 1 snapshot) |

All safety redlines passed on `cand2`: `kvmem_errors = 0`, `orphans = 0`, `min_free_ram = 907.7 MB` (`>= 500 MB`), `min_free_vram = 1,077 MiB` (`>= 400 MiB`).

---

## 2. Variable-Isolated KVMem Micro-Benchmark Sweep (`n = 3` Repeats Each)

Every engine mechanism was tested in isolation first on `kvmem_microbench.py` (`M1` cold 8K prefill, `M2` 5-step warm text, `M3` 6-step warm `1024x576` vision, `M4` interleaved `strata_checkpoint: false` refine + main resume, `M5` peak RAM/VRAM). All runs had `0` errors.

| Config | Mechanism Tested | `M1` Cold 8K | `M3` Vis Wall | `M3` PF | `M3` Dec | `M3` tok/s | `M3` KVM | `M4` Res KVR | Experts | Free VRAM | Free RAM | Strata Priv | Decision |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `baseline-v0` | Stock (`ctx 512K, host 4G, sink 10K, res 4G, el 384, mtp 2`) | `6,247 ms` | `2,485 ms` | `1,238 ms` | `998 ms` | `72.0` | `44.2 ms` | `176.0 ms` | `1,102/1,562` | `1,084 MiB` | `1,271 MB` | `11,462 MB` | Baseline |
| `opt1-memctx` | `--context 65536 --host-mib 1536 --sink 2048 --reserve 2048` | `5,987 ms` | `2,286 ms` (`-8.0%`) | `1,211 ms` | `835 ms` | `75.5` | `40.1 ms` | `83.2 ms` (`-52.7%`) | `1,175/1,601` | `1,084 MiB` | `1,853 MB` | `9,408 MB` | **KEEP** (tuned `host-mib` to `3072` for multi-task) |
| `opt2-mtp3` | `--mtp-drafts 3` alone | `7,503 ms` | `2,259 ms` (`-9.1%`) | `1,177 ms` | `831 ms` | `75.5` | `38.2 ms` | `82.1 ms` | `1,107/1,529` | `1,084 MiB` | `1,344 MB` | `10,501 MB` | **KEEP** |
| `opt3a-headroom` | `--elastic-experts-headroom` + `--vision-elastic-mib 256` | `5,854 ms` | `2,191 ms` (`-11.8%`) | `1,196 ms` | `759 ms` | `75.6` | `37.5 ms` | `84.9 ms` | `1,209/1,562` | `1,061 MiB` | `1,676 MB` | `9,954 MB` | **KEEP** |
| `opt3b-extravram` | `STRATA_POLY_EXTRA_VRAM_MIB=512` | `5,923 ms` | `2,223 ms` | `1,206 ms` | `772 ms` | `77.0` | `39.9 ms` | `83.1 ms` | `935/1,284` | `1,081 MiB` | `1,587 MB` | `10,040 MB` | **REJECT** (fewer GPU experts) |
| `opt4-sm120-env` | SM120 / prefill env bundle | `5,911 ms` | `2,543 ms` (`+2.3%`) | `1,181 ms` | `1,118 ms` | `64.5` | `40.3 ms` | `92.0 ms` | `994/1,409` | `1,084 MiB` | `1,544 MB` | `10,241 MB` | **REJECT** (lost 108 experts to CUDA scratch) |
| `opt5-vis576` | `--vision-tokens 576` | `6,392 ms` | `2,496 ms` (`+0.4%`) | `1,203 ms` | `1,036 ms` | `69.5` | `38.3 ms` | `98.6 ms` | `867/1,284` | `1,084 MiB` | `1,484 MB` | `10,489 MB` | **REJECT** (no speedup + lower visual fidelity) |
| `opt6-vrampool` | `--vram-pool` | `6,084 ms` | `2,320 ms` | `1,171 ms` | `926 ms` | `73.9` | `35.7 ms` | `79.6 ms` | `870/1,284` | `1,084 MiB` | `1,612 MB` | `9,870 MB` | **REJECT** (fewer experts) |
| `opt7-threads14` | `--threads 14` | `5,864 ms` | `2,764 ms` (`+11.2%`) | `1,448 ms` | `1,052 ms` | `64.8` | `39.8 ms` | `90.2 ms` | `1,137/1,562` | `1,084 MiB` | `1,548 MB` | `10,056 MB` | **REJECT** (spills onto slow E/LPE cores) |
| `opt8-eager-gpuvision` | Drop `--vision-elastic`, `--vram-reserve-mib 256` | `5,765 ms` | `2,435 ms` | `1,041 ms` | `1,166 ms` | `58.8` | `41.1 ms` | `58.3 ms` | `1,601` | **`27 MiB`** | `1,133 MB` | `8,743 MB` | **REJECT** (breached `>=400 MiB` VRAM redline, WDDM decode collapse) |
| `opt9a/9b-eager-r768` | Drop `--vision-elastic`, `--vram-reserve-mib 768` (MTP 2/3) | `6,268 ms` | `2,322 ms` | `1,179 ms` | `883 ms` | `80.3` | `38.8 ms` | `58.9 ms` | `1,290` | `539 MiB` | `1,755 MB` | `8,592 MB` | **REJECT** (539 MiB free headless is insufficient once 2 Chrome `<canvas>` windows consume ~500–650 MiB under WDDM) |
| `opt10-wddm-safe` (`Prio 7`) | Same flags as `opt10-p4` but default Task Scheduler `<Priority>7</Priority>` | `8,140 ms` | `2,757 ms` (`+10.9%`) | `1,394 ms` | `1,135 ms` | `62.3` | `40.4 ms` | `68.7 ms` | `1,213/1,569` | `1,037 MiB` | `1,268 MB` | `9,880 MB` | **DIAGNOSTIC** (proved Windows `BelowNormal` paging cliff) |
| **`opt10-p4` (Winner)** | WDDM-safe elastic GPU vision + `ctx 64K / host 3G / sink 2K / res 2K / retained 5 / mtp 3 / elastic 256 + headroom 384/768` at **`Priority = 4` (`Normal`)** | `6,223 ms` | `2,496 ms` (`2,240 ms` warm) | `1,201 ms` | `1,025 ms` (`815 ms` warm) | `67.7` (`88.3` warm) | `39.2 ms` | `83.5 ms` (`-52.6%`) | **`1,209/1,569`** | **`1,043 MiB`** | **`1,586 MB`** | `10,378 MB` | Superseded by `opt11b` |
| `opt11-cpp5-v2` | Fresh Windows `sm_120` `strata-poly.exe` (5 C++ patches: `LargeHostSlabPool`, single-lane `allocate_filled`, `SKIP_CLOSE_END_CP`, `INPLACE_LIVE_CONTINUE`, `INPLACE_SAME_VIEW`) + Co-Design v2 (`res 768`, `Priority = 4`) | `5,835 ms` (`-6.2%`) | **`2,332 ms` (`-6.6%`)** | **`1,084 ms` (`-9.7%`)** | `1,012 ms` | **`71.1`** (`+5.0%`) | **`28.2 ms` (`-28.1%`, KVR `0.1 ms`)** | `106.9 ms` | **`1,327/1,755`** | `809 MiB` | `1,003 MB` | **`9,253 MB`** | Tightened reserve -> `opt11b` |
| **`opt11b-cpp5-v2-res1024`** | Same Windows 5-patch `strata-poly.exe` + Co-Design v2 with `--elastic-physical-reserve-mib 1024` (`Priority = 4`) | **`5,288 ms` (`-15.0%`)** | `2,434 ms` | `1,153 ms` | `1,037 ms` | `69.5` (`M2 73.2`) | **`28.8 ms` (`-26.5%`, KVR `0.1 ms`)** | `105.8 ms` | **`1,323/1,755`** | `823 MiB` (live multi-win **`1,235 MiB`**) | **`1,608 MB`** | **`9,381 MB`** | **DEPLOYED** |

---

## 3. Root-Cause Findings

1. **Windows Task Scheduler `<Priority>7</Priority>` Paging Cliff (Critical OS Finding)**:
   - `schtasks /create` defaults to Priority 7 (`BelowNormal`, `BasePriority = 6` + low memory/IO priority). On a 31.4 GB RAM laptop mapping a 32.77 GB GGUF, Windows Memory Manager aggressively compresses and pages `strata-poly` (`Memory Compression` spiked to `3.6 GB`, `pagefile.sys` to `5.7 GB`), cutting decode throughput nearly in half (`79.4 -> 47.0 tok/s`) and more than doubling prefill (`1.7 -> 4.2 s`).
   - Enforcing `New-ScheduledTaskSettingsSet -Priority 4` (`Normal`, `BasePriority = 8`) completely eliminated this regression.
2. **8 GB RTX 5060 WDDM Multi-Window Safety Floor (`>= 1,000 MiB` Free Headless)**:
   - Headless micro-benchmarks miss Chrome GPU compositor memory (`~500–650 MiB` when two `<canvas>` windows are active in `W2`). Eager GPU vision (`opt9b`, `539 MiB` free headless) crossed the 8 GB WDDM shared-memory spill cliff on live `W2`.
   - Keeping `--vision-elastic --vision-elastic-mib 256 --elastic-experts-headroom --elastic-headroom-mib 384 --elastic-physical-reserve-mib 768` added `+107` GPU experts (`1,102 -> 1,209`) while keeping `1,077–1,081 MiB` free physical VRAM across all 6 multi-window tasks.
3. **Track 2 Co-Design Fixes Drove the Largest End-to-End Speedup (`535.5 -> 381.8 s`, `-28.7%` on top of `cand1`)**:
   - `crates/kv-client/src/kvmem.rs`: stopped injecting `kv_pin: true` on every interactive turn (reserved for `warm_lane` / `prefill_*` / `keepalive` only).
   - `polystrata/serve/duplex.py`: added `"dive-agent"` to the `::turn` isolation set (`("dive-compact", "dive-dsh", "dive-agent")`), restoring `dive-agent` pinned anchor hits from **`0 -> 104`** and cutting snapshot fallbacks `35 -> 27`.
   - `crates/kv-core/src/planner/agent/mod.rs` & `schema.rs`: raised pure-append compaction threshold (`78,000 -> 96,000` est chars, eliminating the 28-step `11.1 s` mid-turn cache miss in `W6`), capped pure-GUI non-thinking `max_tokens` (`1024 -> 512`) and hinted `(max 12 chords per call)` on `send_keys`, eliminating the `37–97 s` runaway truncated chord loops in `W5` (`110.2 -> 53.8 s`, `-51.2%`; `decode_ms/call` `-43.6%`).

---

## 4. Honest Failure Taxonomy (Remaining 3/6 Failures on `win-complex-v1`)

None of the remaining 3 failures are KVMem errors (`kverr = 0`) or harness crashes (`orphans = 0`); all three reflect genuine model/OS difficulties:

- **`W1_arch_canvas_studio` (FAIL in all 3 runs)**: 35B VLM reliably builds `Client`, `Cache`, `DB`, aligns and exports, but misses either the `Gateway` color swatch (`G=False`) or the third edge (`Cache->DB`, `2/3 edges`) before declaring done.
- **`W2_cross_window_visual_ops` (PASS in `baseline`, FAIL in `cand1`/`cand2`)**: 35B VLM intermittently misclicks `EU-West` instead of `Tokyo` on `Ops Console` under ±5–12 px coordinate jitter (known FP/MTP nondeterminism on Q4_K_M / 35B VLM).
- **`W3_multi_app_explorer_web_notepad` (FAIL in all 3 runs, Portal PASS 100%)**: The agent consistently reads `release_brief.txt`, approves the Chrome Release Portal (`portal=True/True/True`), and recovers from the Win11 `.txt` "Open with" dialog via Explorer's address bar — but Win11 Notepad's persistent multi-tab session restore retains stale `release_summary.txt` tabs from earlier runs (`tab 2/6..5/6`), causing edits/`Ctrl+S` to land on an inactive stale tab rather than the active sandbox file.

---

## 5. Rollback Procedure

All pre-optimization KVMem scripts and Python serve files remain backed up with `.bak-baseline-20261227`. On the Windows host, restoring the exact stock `KVMem-Duplex-GPU` baseline is a single command:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\kvmem-duplex\rollback-kvmem-baseline.ps1"
```

Client/core Rust changes stay confined to local git commits on `feat/win-experience-v2` and can be reverted cleanly with `git revert` or `git checkout <baseline-sha>`.
