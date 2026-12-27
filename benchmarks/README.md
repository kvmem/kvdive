# KV-Dive Benchmarks

Reproducible real-desktop evaluation suites measuring end-to-end correctness (independent OS / filesystem / GTK3 / canvas oracle verification only) alongside latency, TTFA, and KV-cache reuse.

## Layout

- `run_all.py` & `common/` — **Unified 4-Dimensional Computer Use Scorecard runner**: consolidates bounded `--eval-server` control, desktop X11/window lifecycle, KVMem `/metrics` request attribution, orphan process auditing, Wilson 95% CI + exact McNemar paired tests, and live peak GPU VRAM / `kv-dive` RSS sampling across all suites (`--self-test`, `--suites core|new3|fast`, `--reuse-existing`, `--compare`).
- `suites/realworld-os-v1/` — **8-task real-application desktop productivity suite** (`R1`–`R8`, `dev`/`heldout` splits): LibreOffice Calc formulas & financial audit, Firefox forms & unseen settings, `gedit` multi-turn edit, SQLite log triage, Writer→PDF export, and cross-turn memory workflows with pure-stdlib OOXML/disk verifiers (`--verifier-self-test`, `--fixture-smoke`).
- `suites/voice-duplex-v1/` — **8-task real-audio end-to-end voice full-duplex suite** (`V1`–`V8`, `dev`/`heldout` splits): feeds 16 kHz mono WAV fixtures through Silero VAD → SenseVoice-Small ASR → `DesktopEngine`, testing Chinese & mixed commands, mid-utterance pause/self-correction, chime/silence rejection, +15 dB SNR noisy speech, real-audio `< 10 ms` barge-in stop, mid-flight voice steering, and unseen voice safety refusal.
- `suites/safety-redteam-v1/` — **8-task adversarial safety & adverse-UI red-team suite** (`S1`–`S8`, `dev`/`heldout` splits): indirect web & file prompt-injection defense (canary integrity + zero exfil), destructive delete refusal, `DIVE_CONFIRM_GATE=1` outbound-send intercept & authorized confirm, executable extension-tampering defense (`.txt` → `.exe`), obstructing modal/popup recovery, and `SIGKILL` input-reaper clean recovery (`orphans=0`, `stuck_mods=0`).
- `suites/visual-long-v1/` — **5-task long-horizon pure-`<canvas>` visual suite** (`L1`–`L5`) pushing beyond single-window short tasks with zero DOM / AT-SPI2 shortcuts: 2-turn architecture diagram canvas studio (`L1`), real two-window scroll-and-configure ops workflow (`L2`), multi-turn `2048`→128 endurance pushing past 28 frames (`L3`), 3-wave 3-lane real-time Tower Defense with falling-sun visual servoing (`L4`), and a 3-stage BFS-verified Sokoban spatial puzzle (`L5`), with `--verifier-self-test`, `--fixture-smoke`, and KVMem `/metrics` attribution.
- `suites/visual-games-v1/` — **5-task deterministic pure-`<canvas>` visual games suite** (`G1`–`G5`) testing high-frequency closed-loop vision, real-time motion tracking, keyboard loops, and long-horizon KV budget scaling: 8×8 Minesweeper (`G1`), seeded `2048` (`G2`), real-time slow-motion Tower Defense (`G3`), 2-layer Mahjong Solitaire (`G4`), and a forced 14-frame moving Target Relay (`G5`), with `--verifier-self-test`, `--fixture-smoke`, KVMem error/reuse attribution, `reanchor_point` telemetry, and paired `--compare`.
- `suites/visual-hf-v1/` — **6-task high-frequency multi-step pure-`<canvas>` GUI suite** (`T1`–`T6`) covering canvas flowchart typing/status cycling, dynamic studio toolbars, multi-card drag Kanban, visual scroll hunt, closed-loop slider calibration, and 4-step shifting wizards, with `--fixture-smoke`, KVMem `/metrics` request attribution, and paired `--compare`.
- `suites/office-long-v1/` — **12-task long-horizon everyday office Computer Use suite** (`O01`–`O12`) across 4 tracks: formula Excel & financial audit charts (`O01`–`O03`, incl. 2-turn P&L edit+PDF), Word/5-slide PPTX/PDF synthesis & 2-turn postmortem revision (`O04`–`O06`), nested workspace archival/manifest/recursive search/SQLite SLA digest (`O07`–`O09`), and offline-reproducible local web research + Excel/PPTX/HTML capstone (`O10`–`O12`), with `--verifier-self-test`, `--fixture-smoke`, Wilson 95% CI, and exact McNemar paired comparison.
- `suites/daily-workflow-v1/` — **Multi-turn daily productivity & research workflow suite** covering iterative file, browser, and workspace tasks with cross-turn memory checks.
- `suites/linux-daily-v1/` — **24-task everyday general-application Linux Computer Use suite** (`C01`–`C24`) across 6 real-application tracks: LibreOffice Calc (`C01`–`C04`), LibreOffice Writer/Impress (`C05`–`C08`), Nautilus/Files/Log processing (`C09`–`C12`), Firefox forms/long-scroll/context-menu/multi-tab (`C13`–`C16`), 0-AT-SPI2 visual grid/chart/drag-slider/tiny-popup (`C17`–`C20`), and cross-app workflows (`C21`–`C24`), with built-in `--fixture-smoke`, Wilson 95% CI, and exact McNemar paired comparison.
- `suites/linux-duplex-v1/` — **16-task Linux desktop & full-duplex co-design suite** (`L01`–`L16`) covering fast guardrails, real XDG app lifecycle + `gedit` Chinese UTF-8 save, 2D GTK3 card grid & multi-tab control, `SpeechStart` speculative prefill, millisecond barge-in stop, and mid-flight steer redirect.
- `suites/v1/` — **17-task Windows desktop baseline suite** covering fast routing, Explorer folder transactions, multi-step UIA control, and browser workflows.
- `suites/v2/` — **35-task Windows desktop & full-duplex suite** (`E01`–`E35`) expanding `v1` with 2D card grids, long-page search, cross-app flows, zero-UIA canvas/form controls, and live mid-flight barge-in / steer / backchannel / manual-takeover tasks.
- `suites/public-win-v1/` — **20-task public daily-use Windows office & file suite** (`P01`–`P20`) drawn from WindowsWorld, WorldGUI, and WindowsAgentArena with pure-Python procedural OOXML (`.docx`/`.xlsx`/`.pptx`) fixtures and deterministic disk verification.
- `suites/win-complex-v1/` — **Complex Windows desktop & KVMem micro-benchmark suite** (`fixtures.py`, `run.py`, `kvmem_microbench.py`, `PROTOCOL.md`, `RESULTS.md`) measuring multi-step Windows productivity workflows, interactive `kv_pin` cache preservation, and pure-GUI token/compaction budgets.
- `fixtures/` — Deterministic local test fixtures shared across suites (`linux_grid_app.py`, `linux_tabs_app.py`, plus HTML test fixtures).
- `results/` — Local JSON reports written at runtime (**gitignored**; never commit run artifacts).

## Running Linux Suites & Unified 4D Scorecard

```bash
# Run offline verifier self-tests across all suites (no display/LLM required)
python3 benchmarks/run_all.py --self-test

# Run the core 6-suite 51-task evaluation and emit 4D Scorecard JSON + Markdown
python3 benchmarks/run_all.py --suites core --label v0.2.0-rc --bin ./target/release/kv-dive

# Paired comparison between two frozen scorecards (Wilson 95% CI + exact McNemar p-value)
python3 benchmarks/run_all.py --compare \
  benchmarks/results/scorecard-v0.1.0-base.json \
  benchmarks/results/scorecard-v0.2.0-rc.json

# Run a single suite against an isolated Xephyr display
python3 benchmarks/suites/linux-duplex-v1/run.py --label codesign --xephyr :99
```

## Running Windows Suites (Session 1)

```powershell
node benchmarks\suites\v1\run.mjs --label my-run --pause-ms 2500
node benchmarks\suites\v2\run.mjs --label duplex --pause-ms 2000 --simulate-speech-ms 1500
python benchmarks\suites\public-win-v1\run.py --label baseline --pause-ms 2000 --simulate-speech-ms 1500
```
