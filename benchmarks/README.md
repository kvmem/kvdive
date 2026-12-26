# KV-Dive Benchmarks

Reproducible real-desktop evaluation suites measuring end-to-end correctness (independent OS / filesystem / GTK3 / canvas oracle verification only) alongside latency, TTFA, and KV-cache reuse.

## Layout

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
- `fixtures/` — Deterministic local test fixtures shared across suites (`linux_grid_app.py`, `linux_tabs_app.py`, plus HTML test fixtures).
- `results/` — Local JSON reports written at runtime (**gitignored**; never commit run artifacts).

## Running Linux Suites (X11 / Xephyr)

```bash
# Run against an isolated Xephyr display (leaves physical desktop untouched)
python3 benchmarks/suites/linux-duplex-v1/run.py --label codesign --xephyr :99

# Compare Stock KVMem vs Co-Designed KVMem paired runs
python3 benchmarks/suites/linux-duplex-v1/run.py --compare \
  benchmarks/results/linux-duplex-stock.json \
  benchmarks/results/linux-duplex-codesign.json

# Self-test verifiers for long-horizon pure-visual benchmarks (no display/LLM needed)
python3 benchmarks/suites/visual-long-v1/run.py --verifier-self-test
```

## Running Windows Suites (Session 1)

```powershell
node benchmarks\suites\v1\run.mjs --label my-run --pause-ms 2500
node benchmarks\suites\v2\run.mjs --label duplex --pause-ms 2000 --simulate-speech-ms 1500
python benchmarks\suites\public-win-v1\run.py --label baseline --pause-ms 2000 --simulate-speech-ms 1500
```
