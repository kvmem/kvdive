# KV-Dive Evaluation Suite (`eval-v1`)

Standalone 17-task real Windows desktop benchmark covering four tracks:
- **A-fast**: Instant cancel, ambiguous fragment clarify, clipboard keys, Word formatting + save, window closeAll.
- **B-files**: Explorer transactional `mkdir`, `rename`, `copy`, and permanent deletion safety refusal.
- **C-compact**: Notepad Chinese entry + save, selective Chrome tab close, in-page site search, scroll with pixel verification, site navigation.
- **D-complex**: Multi-step academic search & reading (public benchmark query: *Leslie Lamport*), Calculator arithmetic.

All verification checks inspect real external desktop state (files on disk, clipboard text, `.docx` XML, Chrome UIA tab list, window titles) rather than trusting model prose replies.

## Usage

Requires Node.js 20+, an unlocked Windows desktop session, KVMem running at `http://127.0.0.1:18200`, and `target\release\kv-dive.exe` built.

```powershell
# Run full 17-task suite (writes to gitignored benchmarks\results\v1-run1.json)
node benchmarks\suites\v1\run.mjs --label run1 --pause-ms 2500

# Run a subset
node benchmarks\suites\v1\run.mjs --label subset --tasks E01,E06,E10

# Compare two runs
node benchmarks\suites\v1\run.mjs --compare benchmarks\results\v1-base.json benchmarks\results\v1-cand.json
```
