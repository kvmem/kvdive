# KV-Dive Benchmarks

Reproducible real-desktop evaluation suites measuring end-to-end correctness (independent OS / filesystem / GTK3 fixture verification only) alongside latency, TTFA, and KV-cache reuse.

## Layout

- `suites/linux-duplex-v1/` — **16-task Linux desktop & full-duplex co-design suite** (`L01`–`L16`) covering fast guardrails, real XDG app lifecycle + `gedit` Chinese UTF-8 save, 2D GTK3 card grid & multi-tab control, `SpeechStart` speculative prefill, millisecond barge-in stop, and mid-flight steer redirect.
- `suites/v1/` — **17-task Windows desktop baseline suite** covering fast routing, Explorer folder transactions, multi-step UIA control, and browser workflows.
- `fixtures/` — Deterministic local test fixtures shared across suites (`linux_grid_app.py`, `linux_tabs_app.py`, plus HTML test fixtures).
- `results/` — Local JSON reports written at runtime (**gitignored**; never commit run artifacts).

## Running `linux-duplex-v1` (Linux X11 / Xephyr)

```bash
# Run against an isolated Xephyr display (leaves physical desktop untouched)
python3 benchmarks/suites/linux-duplex-v1/run.py --label codesign --xephyr :99

# Compare Stock KVMem vs Co-Designed KVMem paired runs
python3 benchmarks/suites/linux-duplex-v1/run.py --compare \
  benchmarks/results/linux-duplex-stock.json \
  benchmarks/results/linux-duplex-codesign.json
```

## Running `v1` (Windows Session 1)

```powershell
node benchmarks\suites\v1\run.mjs --label my-run --pause-ms 2500
node benchmarks\suites\v1\run.mjs --compare benchmarks\results\v1-base.json benchmarks\results\v1-my-run.json
```
