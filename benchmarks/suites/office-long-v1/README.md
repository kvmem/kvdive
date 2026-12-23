# `office-long-v1` — 12-Task Long-Horizon Office Computer Use Benchmark

A frozen, strictly sandboxed, 100% deterministically graded benchmark evaluating **long-horizon everyday office capabilities and performance** across **4 tracks × 3 tasks = 12 tasks** (`O01`–`O12`), including multi-file data pipelines, formula spreadsheets, Word/PowerPoint/PDF generation with embedded charts, recursive workspace search & SQLite analytics, multi-turn iterative document editing, and offline-reproducible browser research workflows.

## Protocol & Rigor Guarantees

1. **Zero LLM-as-Judge**: Every task verifies external ground truth directly — OOXML XML + headless LibreOffice formula recalculation (`.xlsx`), `.docx`/`.pptx` structure (headings, tables, embedded non-blank PNG media), `pdftotext` PDF extraction, PNG signature/dimension/pixel-entropy checks, SQLite table row counts, SHA-256 source-file preservation, and local HTTP portal hit logs.
2. **Offline-Reproducible & Disjoint**: All data and local academic/product/KPI web portals run in an ephemeral localhost HTTP server with isolated Firefox profiles — zero CAPTCHA flakiness, zero external API drift, zero overlap with user workspaces.
3. **Pre-Run Sanity & Oracle Self-Test**: `--verifier-self-test` verifies all 12/12 verifiers reject unmodified state and accept oracle outputs; `--fixture-smoke` verifies every live desktop fixture launches cleanly and fails its initial check before running the agent.
4. **Capability + Performance Metrics**: Captures pass rate with Wilson 95% CI, per-track/per-tier scores, wall time (total / median / P90), TTFA, step counts, KVMem prefix cache hit rate, and exact two-sided McNemar $p$-values via `--compare`.

## Task Inventory (4 Tracks × 3 Tasks = 12)

| ID | Track | Tier | Turns | Task Summary | Deterministic Verifier |
|---|---|---|---|---|---|
| `O01` | `finance-excel` | `L2` | 1 | Clean 18-row procurement CSV vs `dept_caps.xlsx` -> formula audit workbook | ≥2 sheets, `SUM`/`SUMIF` formulas recalc to exact dept/total values (`72300`), anomalies listed, source SHA-256 intact |
| `O02` | `finance-excel` | `L3` | 1 | Merge North+South CSVs + SKU catalog -> Chinese chart PNG + HTML report | Valid non-blank PNG chart (`≥320×200`), HTML embeds `<img>` + exact totals (`286500` rev / `115800` profit) |
| `O03` | `finance-excel` | `L3` | 2 | Build P&L `.xlsx` (`SUM`), then adjust cloud cost + add margin formula + export PDF | `SUM` + `/` formulas recalc to cost `312000`, net `108000`; `q3_pnl.pdf` contains updated figures |
| `O04` | `docs-slides-pdf` | `L2` | 1 | Synthesize 2 Markdown syncs + `q3_release_kpi.pdf` -> Word + PDF report | `.docx` ≥2 headings, ≥1 table, exact KPIs (`148`/`410`/`0.12%`) & owners; `.pdf` synced |
| `O05` | `docs-slides-pdf` | `L3` | 1 | Cross-synthesize MD + CSV + tickets -> 5-slide Chinese `q3_tech_review.pptx` | ≥5 slides, ≥1 table, ≥1 valid non-blank embedded chart image, exact numbers, zero placeholders |
| `O06` | `docs-slides-pdf` | `L3` | 2 | Triage `edge_gateway.log` -> MD+HTML, then surgical revision + sync HTML & PDF | MD, HTML, and PDF all contain revised title, rollback section (`v2.4.1`), exact `504`(6)/`502`(2) counts |
| `O07` | `workspace-ops` | `L2` | 1 | Archive 12 nested dropbox files into 4 category folders + `manifest.json` | All 12 files SHA-256 match in target folders; `manifest.json` indexes all 12 names & exact byte sizes |
| `O08` | `workspace-ops` | `L2` | 1 | Deep recursive search for `"星河计划"` across 6 nested docs -> CSV + MD | Exact 3/3 matching contracts (`423000`), zero distractor leakage (`QL-`/`YH-`) |
| `O09` | `workspace-ops` | `L3` | 1 | Ingest JSONL + CSV (20 events) into SQLite `ops_metrics.db` + `sla_digest.md` | SQLite `events` table has exact 20 rows; digest reports `20`, `5`, `25%`, `billing-api`, `940` ms |
| `O10` | `web-research-gui` | `L2` | 1 | Search local academic portal for `"流式缓存"`, open exact 3 matching PDFs + record MD | Exact 3 matching PDF hits (`ARX-9101/9104/9105`) on portal, 0 distractors/hallucinations |
| `O11` | `web-research-gui` | `L3` | 1 | Read local product pricing & changelog in Firefox + `quote_request.txt` -> Word quote | `.docx` contains `v3.8`, `45` seats, add-on `专用视觉节点`, exact annual total `40800` |
| `O12` | `web-research-gui` | `L3` | 1 | Capstone: merge live KPI portal + `q3_targets.xlsx` -> `exec_brief.pptx` + HTML | `.pptx` ≥4 slides with table + embedded image + merged KPIs (`184`/`93.5`/`642`), HTML synced |

## Usage

```bash
# 1. Headless verifier self-test (cross-platform, zero pip deps)
python3 benchmarks/suites/office-long-v1/run.py --verifier-self-test

# 2. Live fixture smoke check on X11 desktop
DISPLAY=:1 python3 benchmarks/suites/office-long-v1/run.py --fixture-smoke

# 3. Full 12-task run
DISPLAY=:1 python3 benchmarks/suites/office-long-v1/run.py --label baseline-v1

# 4. Paired statistical comparison
python3 benchmarks/suites/office-long-v1/run.py --compare \
  benchmarks/results/office-long-v1-baseline-v1.json \
  benchmarks/results/office-long-v1-upgraded.json
```
