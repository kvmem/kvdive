# Playbook 01: Frontend Fix + Live Browser Click-Test via KV-Dive MCP

## Prompt to paste into Claude Code / Codex / Antigravity / Cursor

> Work in `examples/mcp-playbooks/01-frontend-live-verify/`.
> 1. Inspect `app.html` and fix the 20% Annual Discount calculation bug (`4 seats * $50 = $200`, with 20% discount should display `Total: $160.00`).
> 2. Open `app.html` in a real browser and use KV-Dive MCP tools (`list_windows`, `inspect_window`, `act_control` or `click_point`, and `screenshot`) to check the **Apply 20% Annual Discount** box, click **Calculate Total**, and verify visually that the rendered page shows `Total: $160.00`.
> 3. Save a live browser screenshot proof to `proof.png` using KV-Dive MCP `screenshot(save_path=...)` and run `python3 verify.py`.
