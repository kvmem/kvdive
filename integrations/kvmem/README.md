# KVMem Full-Duplex Co-Design Integration

`kvdive` remains a **pure client** that works out of the box against stock KVMem, `llama.cpp`, and vLLM. When paired with a PolyStrata-based KVMem server, this directory provides a self-contained, zero-intrusion serving-layer adapter implementing **KV-Dive × KVMem Co-Design Protocol v1** (see [docs/protocol/kvmem-duplex.md](../../docs/protocol/kvmem-duplex.md)).

## Files

- `codesign.py` — Standalone `DuplexCoordinator`, `PriorityFifoLock`, `run_duplex_prefill`, and `run_vision_preencode` implementing:
  - 3-tenant serving isolation (`fast` vs `background` vs `external`) and 4-tier `kv_priority` admission (`interrupt (0)` > explicit `interactive (1)` > unlabelled external workers `(2)` > `background (3)`), letting KV-Dive's fast brain jump ahead of queued slow-brain turns without aborting in-flight work (`priority_fastlane_jumps` telemetry)
  - Zero-decode `prefill_only: true` (`GEN 0 prefill=1`) preserving `kvmem.Prompt` boundaries (`dive-compact-live` & `dive-agent-live`)
  - Pinned anchor slot telemetry (`kv_pin: true`)
  - Millisecond scoped server-side cancellation (`POST /v1/kv/interrupt` with `scope`: `"background"` | `"fast"` | `"all"` — `scope="fast"` cancels fast-brain + background work while protecting concurrent external slow-brain / Web UI sessions) and capability discovery (`GET /v1/kv/capabilities`)
  - Optional lock-free CPU vision pre-encoding (`POST /v1/vision/preencode`) during `SpeechStart`
- `apply_to_polystrata.py` — Idempotent 6-hook patcher (`--revert` supported) auto-detecting either source (`terminal/serve/server.py`) or packaged (`serve/server.py`) PolyStrata layouts without modifying upstream binaries (`strata-poly`).
- `test_codesign.py` — Offline unit tests verifying multi-tenant isolation, 4-tier fast-lane jumps, priority preemption, `skipped_busy`, zero-decode prefill, millisecond scoped interrupt, and slot eviction tracking.

## Usage

```bash
# 1. Verify unit tests offline
python3 integrations/kvmem/test_codesign.py

# 2. Apply to an isolated copy of PolyStrata (never modify an active checkout in place)
cp -a /path/to/kvmem/backends/polystrata ~/kvdive-runtime/polystrata-codesign
python3 integrations/kvmem/apply_to_polystrata.py ~/kvdive-runtime/polystrata-codesign

# 3. Launch KVMem pointing --source at the patched copy
python3 /path/to/kvmem/tools/polystrata/server.py \
  --source ~/kvdive-runtime/polystrata-codesign \
  --model /path/to/Qwen4-35B-A3B.gguf \
  --host 127.0.0.1 --port 18200 \
  --history-reuse --retained-sessions 8

# 4. Confirm live capability negotiation from KV-Dive
./target/release/kv-dive --check
# -> KVMem Co-Design: ACTIVE (v1, prefill_only=true, interrupt=true, priority=true)
```

To revert the patched copy back to stock PolyStrata:

```bash
python3 integrations/kvmem/apply_to_polystrata.py --revert ~/kvdive-runtime/polystrata-codesign
```
