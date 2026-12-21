# KVMem Co-Design Integration

`kvdive` is intentionally maintained as a **pure client** repository:

- All standard OpenAI-compatible multimodal servers (stock KVMem, `llama.cpp`, vLLM) work out of the box via `crates/kv-client`.
- Optional KVMem full-duplex serving extensions (`kv_priority`, `prefill_only`, pinned anchor lanes, explicit eviction telemetry, and mid-turn prefix rollback) are specified in [docs/protocol/kvmem-duplex.md](../../docs/protocol/kvmem-duplex.md).
- Production server-side implementations belong in the upstream [`kvmem/kvmem`](https://github.com/kvmem/kvmem) repository rather than duplicating KVMem server sources here.
- This directory is reserved for lightweight protocol schemas, compatibility test shims, or mock server fixtures used to verify `kv-client` against the duplex contract offline.
