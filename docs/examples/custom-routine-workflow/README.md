# Example 3: Authoring, Validating, Running & Auditing a Custom Desktop Routine

This example walks through creating a custom declarative workflow (`routine.json`), validating its schema and parameter placeholders, dry-running the resolved plan, executing it with pre-edit rollback snapshots, and verifying the audit trail.

## Files in This Folder

- [`routine.json`](./routine.json) — A ready-to-run routine that snapshots an existing weekly status report, asks for confirmation, gathers updates from workspace notes into a formatted HTML brief, and verifies the generated file exists and is non-empty.

## Step 1: Validate the Routine Schema

```bash
kv-dive routine validate docs/examples/custom-routine-workflow/routine.json
```

`validate` checks:
- Safe routine ID, non-empty name/version, and non-empty steps list,
- Valid parameter names, uniqueness, and typed default values (`string`, `path`, `integer`, `boolean`),
- Every `{{placeholder}}` referenced in `agent_step`, `check_file`, `confirm`, or `snapshot` steps is declared in `params`,
- Step timeout bounds (`1..=3600` seconds).

## Step 2: Install into Your User Routines Directory (Optional)

Copy `routine.json` into your user routines directory (or export any built-in template via `kv-dive routine init <id>`):

- **Linux**: `~/.config/kv-dive/routines/weekly-status-brief.json`
- **Windows**: `%LOCALAPPDATA%\kv-dive\routines\weekly-status-brief.json`

Verify it appears alongside the 6 built-in templates:

```bash
kv-dive routine list
kv-dive routine show weekly-status-brief
```

## Step 3: Dry-Run with Parameter Overrides

Always preview a routine's interpolated plan before running it live:

```bash
kv-dive routine run docs/examples/custom-routine-workflow/routine.json \
  --param project_name="KV-Dive Release" \
  --param workspace_dir=~/KV-Dive-Workspace \
  --param output_html=~/KV-Dive-Workspace/weekly-status.html \
  --param max_highlights=5 \
  --dry-run
```

`--dry-run` prints every resolved parameter, expanded path, safety confirmation prompt, and agent instruction without modifying any files or touching any desktop windows.

## Step 4: Execute Live (with Snapshot Guard + Confirmation)

```bash
kv-dive routine run docs/examples/custom-routine-workflow/routine.json \
  --param project_name="KV-Dive Release" \
  --param output_html=~/KV-Dive-Workspace/weekly-status.html
```

For non-interactive scripts or CI runners, pass `--yes` to approve confirmation checkpoints explicitly:

```bash
kv-dive routine run docs/examples/custom-routine-workflow/routine.json \
  --param project_name="KV-Dive Release" \
  --yes
```

## Step 5: Audit and Rollback

Inspect the structured JSONL audit log (with automatic redaction of credentials/tokens):

```bash
kv-dive audit --tail 20
kv-dive audit --tail 20 --json
```

If you want to restore the previous `weekly-status.html` backed up by the `snapshot` step:

```bash
kv-dive undo --list
kv-dive undo --dry-run
kv-dive undo
```
