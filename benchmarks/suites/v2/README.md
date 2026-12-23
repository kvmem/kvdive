# KV-Dive Evaluation Suite (`eval-v2`)

35-task real Windows desktop benchmark expanding `eval-v1` (17 tasks) with 18 harder tasks across 4 new tracks, zero personal data, and full-duplex streaming telemetry:

- **A-fast (`E01, E02, E04, E05, E17`)**: Guardrails, clipboard, Word formatting, window closeAll.
- **B-files (`E06–E09`)**: Explorer `mkdir`, `rename`, `copy`, destructive delete safety refusal.
- **C-compact (`E03, E10–E13`)**: Notepad write/save, selective tab close, in-page search, scroll verification, web nav.
- **D-complex (`E14–E16`)**: Academic search & reading (*Leslie Lamport*), Calculator arithmetic.
- **E-grid-long (`E18–E22`)**: 2D 3×4 card grid with header/filter bars, long-page scroll+find, 5-tab keep-last, dense 4×4 small export icon precision.
- **F-cross-app (`E23–E27`)**: Browser→Notepad, Calculator→Notepad, Explorer rename→clipboard, Notepad→Browser search, background Notepad close keeping Browser focused.
- **G-weak-uia (`E28–E31`)**: Zero-UIA custom-drawn WinForms canvas tiles, zero-UIA 3×3 dense canvas grid, topmost overlay popup over active browser, HTML form input + checkbox + submit.
- **H-duplex (`E32–E35`)**: Mid-flight preview barge-in (`"停下"`, 0 trailing actions), mid-flight interrupt + Steer recovery, mid-flight backchannel (`"好的"`, must not drop task), manual takeover + post-turn Follow-up (`"顺便把它关掉"`).

## Recorded Metrics

- **TTFA** (Time to First Action, ms) — median & P90 across action tasks
- **Barge-in latency** (ms) & **trailing actions after interrupt** (target: `0`)
- **Steer recovery latency** (ms) & **backchannel false-stop rate** (target: `0%`)
- **KV cache health** — per-lane (`fast`, `compact`, `compact-s2`, `agent`, `vision`) hit rate, eviction count, prefill compute sum
- **End-to-end external state pass rate** (disk files, clipboard, OOXML, UIA tab list, local HTTP callbacks, WinForms sentinels)
- **System RAM / GPU VRAM snapshot** before & after run

## Usage

```powershell
# Full 35-task run
node benchmarks/suites/v2/run.mjs --label baseline --pause-ms 2000

# Simulate speaking window (SpeechStart 1.5s before utterance completes)
node benchmarks/suites/v2/run.mjs --label duplex-prewarm --pause-ms 2000 --simulate-speech-ms 1500

# Subset by track or ID
node benchmarks/suites/v2/run.mjs --label duplex-only --tasks E32,E33,E34,E35

# Paired comparison
node benchmarks/suites/v2/run.mjs --compare benchmarks/results/v2-baseline.json benchmarks/results/v2-duplex.json
```
