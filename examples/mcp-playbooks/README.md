# KV-Dive Cross-Agent MCP Playbooks

Three self-contained, zero-configuration playbooks demonstrating how **Claude Code**, **Codex CLI**, **Antigravity (`agy`)**, or **Cursor** can use `kv-dive --mcp` as their native desktop eyes & hands.

## 60-Second Setup

```bash
# 1. Install KV-Dive (macOS / Linux / Windows) and verify readiness
kv-dive doctor

# 2. Auto-register KV-Dive MCP in your coding agent (creates .bak backup automatically)
kv-dive mcp-config --client claude-code --install
# or: --client codex | --client antigravity | --client cursor | --client windsurf
```

## Playbooks

| # | Playbook | What the Coding Agent + KV-Dive Do Together |
|---|---|---|
| 01 | [`01-frontend-live-verify/`](01-frontend-live-verify/PROMPT.md) | Fix a real UI math bug in `app.html`, open it in a real browser via KV-Dive MCP, click-test the interactive promo toggle, capture a live screenshot proof, and pass `verify.py`. |
| 02 | [`02-research-data-report/`](02-research-data-report/PROMPT.md) | Analyze `experiment_runs.csv`, build an HTML + inline-SVG chart report, open it on the desktop via KV-Dive MCP, visually verify layout & labels with `screenshot`, and pass `verify.py`. |
| 03 | [`03-cross-app-reconcile/`](03-cross-app-reconcile/PROMPT.md) | Inspect a rendered local web dashboard (`portal_dashboard.html`) through KV-Dive MCP, reconcile every row against `invoices.csv`, write `reconciliation_report.md` with exact deltas, and verify clean rollback snapshots. |
