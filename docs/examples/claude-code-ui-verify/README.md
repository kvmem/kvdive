# Example 1: Live Local UI Verification with Claude Code + KV-Dive MCP

This example shows how to give **Claude Code** live desktop eyes and hands via KV-Dive's 16-tool stdio MCP server so it can edit frontend/app code, visually inspect the running app on your Windows or Linux desktop, test real clicks and form flows, and leave a sanitized audit trail.

## Prerequisites

- `kv-dive` installed on Windows (x64) or Linux (x64 X11) — see [docs/packaging.md](../../packaging.md).
- Claude Code CLI (`claude`) installed.
- Any multimodal vision endpoint configured in KV-Dive (`kv-dive init --preset anthropic` / `openai` / `kvmem`).

## Step 1: Preview and Auto-Install the MCP Server Entry

First inspect what will be merged without touching `~/.claude.json`:

```bash
kv-dive mcp-config --client claude-code --install --dry-run
```

Then install it safely (KV-Dive preserves all existing keys/servers in `~/.claude.json` and writes a timestamped `.bak` backup before modifying an existing file):

```bash
kv-dive mcp-config --client claude-code --install
```

Verify connectivity and permissions:

```bash
claude mcp list
kv-dive doctor
```

You should see `kv-dive` registered as a stdio MCP server and `kv-dive doctor` reporting `READY`.

## Step 2: Run Your Local App & Let Claude Code Verify the UI

Start any local web server (for example on `http://127.0.0.1:3000`) and open it in your browser, or let KV-Dive launch it for you. Then prompt Claude Code:

```text
Using the kv-dive MCP tools:
1. Call `list_windows` and focus the browser window showing http://127.0.0.1:3000.
2. Call `inspect_window` to read the accessibility tree (zero vision tokens) and verify the primary navigation links and submit button exist.
3. Call `desktop_do` to fill the demo search form with "latency benchmark", submit it, and confirm the result panel updates cleanly.
4. Capture a `screenshot` of the result state, check for visual clipping or overlap, and summarize pass/fail in `ui-verify-report.md`.
```

### Why this workflow is fast

- `list_windows`, `inspect_window`, and `act_control` use native Windows UIA / Linux AT-SPI2 trees with **zero vision tokens**.
- `desktop_do` delegates multi-step GUI clicking/typing to KV-Dive's local fast loop while Claude Code stays focused on code edits and assertions.
- `DIVE_CONFIRM_GATE=1` (enabled by default by `mcp-config --install`) guards destructive actions, and physical mouse takeover or `Alt+Shift+S` pauses automation immediately.

## Step 3: Or Run the Reusable Smoke Routine Directly

You can run the same verification loop from the terminal without opening Claude Code:

```bash
# Preview the interpolated execution plan (zero side effects)
kv-dive routine run ui-smoke-verify \
  --param target_url=http://127.0.0.1:3000 \
  --param report_path=~/KV-Dive-Workspace/ui-verify-report.md \
  --dry-run

# Execute the routine
kv-dive routine run ui-smoke-verify \
  --param target_url=http://127.0.0.1:3000 \
  --param report_path=~/KV-Dive-Workspace/ui-verify-report.md
```

## Step 4: Inspect the Sanitized Audit Log

Every routine run, MCP install, and pre-edit snapshot is recorded in an append-only JSONL audit log with API keys and bearer tokens automatically redacted:

```bash
kv-dive audit --tail 20
```
