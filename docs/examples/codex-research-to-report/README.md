# Example 2: Desktop Research-to-Report Loop with Codex CLI + KV-Dive MCP

This example wires **OpenAI Codex CLI** to **KV-Dive** over stdio MCP so Codex can read open desktop windows and local browser sources, synthesize structured findings into a workspace report, and keep automatic pre-edit file rollback snapshots in case you want to revert.

## Prerequisites

- `kv-dive` installed on Windows (x64) or Linux (x64 X11) — see [docs/packaging.md](../../packaging.md).
- Codex CLI (`codex`) installed.
- Provider configured via `kv-dive init --preset openai` (or `kvmem` / `ollama` / `anthropic`).

## Step 1: Safely Merge KV-Dive into `~/.codex/config.toml`

Preview the surgical TOML merge first (zero writes):

```bash
kv-dive mcp-config --client codex --install --dry-run
```

Apply the installation — KV-Dive preserves your existing Codex settings, comments, and other `[mcp_servers.*]` entries, and creates a timestamped `.bak` copy if `~/.codex/config.toml` already exists:

```bash
kv-dive mcp-config --client codex --install
```

Confirm registration:

```bash
codex mcp list
kv-dive doctor
```

The installer writes only the `[mcp_servers.kv-dive]` and `[mcp_servers.kv-dive.env]` tables:

```toml
[mcp_servers.kv-dive]
command = "/usr/bin/kv-dive"
args = ["--mcp"]

[mcp_servers.kv-dive.env]
KVMEM_URL = "https://api.openai.com/v1"
KVMEM_MODEL = "gpt-4o"
DIVE_API_MODE = "openai_responses"
KVMEM_API_KEY = "${OPENAI_API_KEY}"
DIVE_CONFIRM_GATE = "1"
```

> Notice `KVMEM_API_KEY` uses an environment variable reference (`${OPENAI_API_KEY}`) rather than writing plaintext secrets into `config.toml`.

## Step 2: Run the Research-to-Report Workflow

With your reading tabs or local PDFs/notes open on the desktop, start a Codex task:

```bash
codex exec "Use the kv-dive MCP server to inspect my open browser tabs and document windows about 'KV-cache quantization'. Summarize the top 5 findings with titles, dates, and key numbers into ~/KV-Dive-Workspace/research-digest.md, then open the report so I can review it."
```

Codex uses:
- `list_windows` and `inspect_window` to enumerate open desktop sources cheaply,
- `desktop_do` / `scroll` / `screenshot` only when visual inspection of charts or tables is needed,
- its own filesystem tools to write a clean Markdown report.

## Step 3: Run the Same Flow as a Repeatable Routine with Rollback

KV-Dive ships a built-in `research-digest` routine that snapshots any existing output file before overwriting it:

```bash
# 1. Inspect parameters & steps
kv-dive routine show research-digest

# 2. Preview resolved plan
kv-dive routine run research-digest \
  --param topic="KV-cache quantization" \
  --param max_sources=5 \
  --param output_path=~/KV-Dive-Workspace/research-digest.md \
  --dry-run

# 3. Execute
kv-dive routine run research-digest \
  --param topic="KV-cache quantization" \
  --param max_sources=5 \
  --param output_path=~/KV-Dive-Workspace/research-digest.md
```

## Step 4: Roll Back Any File Overwrite Safely

If the newly generated report overwrote an earlier draft you preferred, inspect snapshots and restore with one command:

```bash
# List available SHA-256 verified snapshots
kv-dive undo --list

# Preview restore without touching disk
kv-dive undo --dry-run

# Restore the latest snapshot (or pass --id <SNAPSHOT_ID>)
kv-dive undo
```

Check the redacted audit history afterwards:

```bash
kv-dive audit --tail 15
```
