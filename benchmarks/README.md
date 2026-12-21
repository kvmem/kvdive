# KV-Dive Benchmarks

Reproducible real-desktop evaluation suites for measuring end-to-end correctness (external OS/file/window verification only) and latency / KV-cache efficiency.

## Layout

- `suites/v1/` — 17-task baseline regression suite covering fast routing, Explorer folder transactions, multi-step UIA control, and browser workflows.
- `suites/v2/` — *(planned)* Expanded general & full-duplex suite (~35 tasks: 2D grids, cross-app workflows, weak-UIA visual fallback, and barge-in / steer / follow-up latency tracks).
- `fixtures/` — Deterministic local HTML/UI test pages shared across suites.
- `results/` — Local JSON reports written at runtime (**gitignored**; never commit run artifacts).

## Running Suite v1 (Windows Session 1)

```powershell
node benchmarks\suites\v1\run.mjs --label my-run --pause-ms 2500
node benchmarks\suites\v1\run.mjs --compare benchmarks\results\v1-base.json benchmarks\results\v1-my-run.json
```
