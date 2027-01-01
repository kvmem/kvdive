# Playbook 02: Research Data Analysis + Visual Chart Report Verification

## Prompt to paste into Claude Code / Codex / Antigravity / Cursor

> Work in `examples/mcp-playbooks/02-research-data-report/`.
> 1. Read `experiment_runs.csv`, compute the fastest run (`R02`, `14.8s`), highest pass rate (`89.5%`), and speedup vs `R01` (`5.01x`), and generate a self-contained `report.html` containing a summary table and an inline `<svg>` bar chart comparing `pass_rate_pct` and `median_wall_s`.
> 2. Open `report.html` in the desktop browser and inspect it via KV-Dive MCP (`list_windows` + `screenshot(save_path=...)` saved to `report_preview.png`) to confirm the chart renders cleanly with legible labels.
> 3. Run `python3 verify.py`.
