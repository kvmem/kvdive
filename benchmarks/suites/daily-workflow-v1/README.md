# `daily-workflow-v1` — Dev/Research, Async Concurrency & Resilience Benchmark

A 12-task deterministic Linux desktop benchmark exercising everyday Computer Use workflows across three tracks (4 tasks per track, zero LLM judges):

| Track | IDs | Focus |
|---|---|---|
| `dev-research` | `D01`–`D04` | Evince PDF formula verification, VS Code debugging + `unittest`, Firefox local spec portal + VS Code analysis repo, VS Code foreground interaction during async background refactor |
| `async-concurrent` | `A01`–`A04` | Dual background worker concurrency + sub-second foreground app control, targeted single-job cancel preserving sibling job, pathless post-completion follow-up revision, mid-flight requirement change |
| `resilience-chores` | `R01`–`R04` | Forgotten-name recently-modified file hunt among decoys, mixed UTF-8 + Windows GBK Chinese ZIP extraction without mojibake, PDF selective page drop & merge, live GTK3 external-modification modal dialog recovery |

## Usage

```bash
# 1. Headless verifier self-test (verifies init=FAIL -> oracle=PASS for all 12 tasks)
python3 benchmarks/suites/daily-workflow-v1/run.py --verifier-self-test

# 2. Live X11 fixture smoke check
DISPLAY=:1 python3 benchmarks/suites/daily-workflow-v1/run.py --fixture-smoke

# 3. Full Route B (fast brain + slow-brain worker) benchmark run
DISPLAY=:1 python3 benchmarks/suites/daily-workflow-v1/run.py --use-worker --label baseline-v1

# 4. Paired statistical comparison (Wilson 95% CI + exact two-sided McNemar)
python3 benchmarks/suites/daily-workflow-v1/run.py --compare base.json cand.json
```
