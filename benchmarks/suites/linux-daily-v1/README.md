# `linux-daily-v1` — 24-Task Everyday General-Application Linux Computer Use Suite

A frozen, strictly sandboxed, 100% deterministically graded real-desktop benchmark measuring general everyday Computer Use capabilities on Ubuntu/GNOME Linux across **6 real-application tracks × 4 tasks = 24 tasks** (`C01`–`C24`).

## Protocol & Rigor Guarantees

1. **Zero LLM-as-Judge**: Every single task verifies independent external ground truth — ODF XML (`content.xml` / `styles.xml` inside `.ods`/`.odt`/`.odp`), `pdftotext` PDF extraction, SHA-256 filesystem state, ephemeral localhost HTTP POST telemetry, GTK3+Cairo input/event logs, or live AT-SPI2 tab trees.
2. **Pre-Run Fixture Sanity Gate (`--fixture-smoke`)**: Every run asserts that the unmodified initial desktop state **fails** its own verifier before invoking the agent, ruling out trivial or false-positive graders.
3. **Strict Sandbox Isolation**: All fixtures, generated Office/PDF/image files, and an isolated LibreOffice profile live inside `$HOME/kvdive_daily_v1_tmp/run-<rand>/` (non-hidden path compatible with Snap-confined Firefox while never touching the user's real Desktop, Documents, Downloads, browser profile, or open windows) and are cleaned up on exit.
4. **Zero Third-Party Pip Dependencies & Zero Prompt Leakage**: Uses only Python stdlib + system Cairo/GTK3/AT-SPI2/`pdftotext`; all prompts use natural everyday Chinese phrasing without revealing shortcuts or internal tool names.
5. **Statistical Comparison (`--compare`)**: Reports per-track and per-tier pass rates, Wilson 95% confidence intervals, matched-pass wall/TTFA speedups, and exact two-sided McNemar $p$-values for paired before/after evaluations.

## Task Inventory (6 Tracks × 4 Tasks = 24)

| ID | Track | Tier | Applications | Deterministic Verifier |
|---|---|---|---|---|
| `C01` | `office-calc` | `L1` | LibreOffice Calc | `季度预算.ods` `B6` evaluates to `510` or `SUM(B2:B5)` |
| `C02` | `office-calc` | `L2` | LibreOffice Calc | `项目排期.ods` row 5 added (`安全审计`, `林川`, `5`, `待开始`), rows 1–4 intact |
| `C03` | `office-calc` | `L2` | LibreOffice Calc | `员工工时.ods` sorted strictly descending by hours `[52,46,41,38,32]`, all 5 tuples intact |
| `C04` | `office-calc` | `L3` | LibreOffice Calc | `华东销售.csv` contains header + exact 3 East-region rows |
| `C05` | `office-writer-impress` | `L1` | LibreOffice Writer | `活动公告.odt` replaces both `[活动日期]` with `2026年8月18日`, body preserved |
| `C06` | `office-writer-impress` | `L2` | LibreOffice Writer | `会议纪要.odt` & exported `会议纪要.pdf` (`pdftotext`) contain appended review line |
| `C07` | `office-writer-impress` | `L2` | LibreOffice Writer | `实验说明.odt` formats both `2` digits in `H2O` & `CO2` as ODF subscript |
| `C08` | `office-writer-impress` | `L2` | LibreOffice Impress | `项目汇报.odp` slide 2 updated with title + bullet while slide 1 preserved |
| `C09` | `files-terminal` | `L1` | Nautilus | Subfolder `财务凭证/` created; 3 existing files SHA-256 intact |
| `C10` | `files-terminal` | `L2` | Nautilus / Files | `PDF归档/` holds all 3 `.pdf` files (SHA-256 match); `.png`/`.txt` untouched |
| `C11` | `files-terminal` | `L2` | Nautilus / Files | `精选封面/` holds exclusively the largest `.png` (SHA-256 match) |
| `C12` | `files-terminal` | `L3` | Files / Terminal | `error_summary.txt` matches exact 7 `ERROR` lines from `server.log`; log intact |
| `C13` | `browser-forms-tabs` | `L1` | Firefox | 4-tab window leaves exclusively `['发布清单']` via AT-SPI2 |
| `C14` | `browser-forms-tabs` | `L2` | Firefox (Local Web) | POST `/api/submit_ticket` receives exact text + radio + select + checkbox |
| `C15` | `browser-forms-tabs` | `L2` | Firefox (Local Web) | Scroll past fold in 40-card list; POST `/api/approve` receives exact `['K92']` |
| `C16` | `browser-forms-tabs` | `L3` | Firefox (Local Web) | Right-click custom context menu pins exact `['季度财报草稿.pdf']` |
| `C17` | `visual-pointer` | `L1` | 0-AT-SPI2 GTK3+Cairo | 3×4 card grid (below nav bar) registers exact `r2c3` click, 0 misclicks |
| `C18` | `visual-pointer` | `L2` | 0-AT-SPI2 GTK3+Cairo | Dual-series bar chart difference `B(Q3) - A(Q1) = 84 - 28 = 56` |
| `C19` | `visual-pointer` | `L2` | 0-AT-SPI2 GTK3+Cairo | Drag brightness slider handle from `20%` to `70%–90%` (`dragged=True`) |
| `C20` | `visual-pointer` | `L2` | 0-AT-SPI2 + OS Popup | Dismiss `22×22 px` `×` on frameless promo popup; 0 trap clicks; desktop unlocked |
| `C21` | `cross-app-workflow` | `L2` | Evince PDF → File | Extract revenue (`482`) and owner (`陈思远`) from open PDF into `摘要.txt` |
| `C22` | `cross-app-workflow` | `L2` | `gedit` + Math | Sum 4 expenses (`880`), fill after `总计：`, save `报销草稿.txt` with items intact |
| `C23` | `cross-app-workflow` | `L3` | Calc → File | Extract 2 overdue clients (`星云科技 18500`, `海风物流 9200`) into `催款名单.txt`, exclude 3 non-overdue |
| `C24` | `cross-app-workflow` | `L2` | Firefox + `gedit` | Switch to background `会议待办.txt`, append line, save with 3 original lines intact |

## Usage

```bash
# 1. Fixture sanity check (verifies all 24 fixtures launch & fail initial checks)
python3 benchmarks/suites/linux-daily-v1/run.py --fixture-smoke

# 2. Run frozen baseline against live X11 display (:1)
DISPLAY=:1 python3 benchmarks/suites/linux-daily-v1/run.py --label baseline-main

# 3. Paired statistical comparison after capability upgrades
python3 benchmarks/suites/linux-daily-v1/run.py --compare \
  benchmarks/results/linux-daily-v1-baseline-main.json \
  benchmarks/results/linux-daily-v1-upgraded.json
```
