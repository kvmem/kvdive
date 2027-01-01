# Playbook 03: Cross-App Live Web Portal vs Local CSV Reconciliation

## Prompt to paste into Claude Code / Codex / Antigravity / Cursor

> Work in `examples/mcp-playbooks/03-cross-app-reconcile/`.
> 1. Open `portal_dashboard.html` in the browser and inspect the live ledger values via KV-Dive MCP (`list_windows`, `inspect_window`, `screenshot`).
> 2. Reconcile the live portal values against `invoices.csv` (note `INV-102` shows `$740` in the portal vs `$680` in CSV — a `+$60` discrepancy!).
> 3. Write `reconciliation_report.md` summarizing the mismatch (`INV-102`, `680`, `740`, `60`), save a browser screenshot to `portal_proof.png`, and run `python3 verify.py`.
