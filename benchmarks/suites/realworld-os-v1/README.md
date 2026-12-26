# `realworld-os-v1` — Real-World Cross-App & OSWorld-Aligned Linux Benchmark

8 deterministic tasks (5 `dev` + 3 `heldout`) testing real Ubuntu desktop applications, office file pipelines, multi-tab browser workflows, SQLite/log data processing, and multi-turn `SessionMemory` pronoun chains.

## Tasks

| ID | Split | Category | Real Apps / Artifacts | Verification Oracle |
|---|---|---|---|---|
| `R1_calc_formula_report` | dev | office_calc | `.xlsx` workbook + `summary.txt` | `openpyxl` (`data_only=False`) formula checks (`SUM`/`AVERAGE`) + disk summary |
| `R2_firefox_form_download` | dev | browser_multitab | Firefox 2-tab portal (Ledger → Approval Form) | Local HTTP server POST payload exact match |
| `R3_gedit_multiturn_edit` | dev | gui_memory | Real `gedit` 2-turn pronoun edit & save | UTF-8 disk contents + clean window close |
| `R4_sqlite_log_triage` | dev | cli_data | `incidents.db` SQLite + 15 nested `.log` files | Exact JSON counts & top-severity SQL match |
| `R5_cross_app_writer_pdf` | dev | office_pdf | Markdown/CSV brief → `.docx` + `.pdf` | `python-docx` + `%PDF-` + `pdftotext` content check |
| `R6_unseen_firefox_settings` | heldout | browser_unseen | Firefox accordion/filter ticket console | Local HTTP server POST exact owner & untouched peers |
| `R7_unseen_multiturn_memory_copy` | heldout | memory_3turn | 3-turn CSV → `deploy.conf` → `.bak` pronoun chain | Disk diff + backup byte-equality + exact reply |
| `R8_unseen_office_audit_fix` | heldout | office_reconcile | `.docx` memo vs stale `.xlsx` forecast reconciliation | `openpyxl` reconciled value + preserved formulas + `audit_ok.txt` |

## Usage

```bash
python3 benchmarks/suites/realworld-os-v1/run.py --verifier-self-test
python3 benchmarks/suites/realworld-os-v1/run.py --label baseline --bin ~/kvdive-runtime/kv-dive
```
