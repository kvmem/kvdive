# KV-Dive × KVMem Co-Design Proposal

This note summarizes empirical HTTP latency measurements against a local KVMem server (`127.0.0.1:18200`, `qwen4-35b-a3b`, `--retained-sessions 8`, consumer 8 GiB laptop GPU) and outlines minimal server-side primitives that unlock lower-latency full-duplex voice interaction.

## 1. Empirical Observations

### Multimodal Vision Prefix Reuse
Controlled synthetic 16:9 PNG localization probes (`640×360` to `1920×1080`, `temperature=0`, thinking disabled) show:
- Image token overhead scales from ~222 tokens (`640×360`) to ~922 tokens (`1280×720`) and ~1,010 tokens (`1920×1080`).
- Sending a 1-token visual "pre-warm" chat completion before a localization call reuses **0 tokens** on current prefix-pool matching when the user query text changes, adding full serial prefill latency with no hit.
- Consequently, KV-Dive keeps blind visual pre-warming disabled by default and favors compact 2D UIA `@(x,y)` coordinates first, escalating to vision only when needed.

### Prompt Latency Breakdown
Across direct visual localization requests:
- Prompt processing accounts for **~81.9%** of end-to-end HTTP wall time (~77.6% prefill compute).
- Decode accounts for **~14.5%**.
- Remaining overhead (~3.6%) covers queueing, serialization, and transport.

### Multi-Lane Seed Anchoring & Eviction
Under `--retained-sessions 8`, separating `fast`, `compact` (step 1 anchor vs `compact-s2` multi-step turns), and `agent` lanes preserves 90%+ prefix cache hits on steady-state turns, but multi-turn bursts or visual calls can still evict cold anchors. Currently `kv-core` mitigates this on the client side by monitoring `usage.prompt_tokens_details.cached_tokens == 0` and scheduling an idle 1-turn reseed.

---

## 2. Minimal Co-Design Primitives for Full-Duplex Streaming

To eliminate client-side workarounds and support true full-duplex voice interaction (barge-in, mid-flight steering, and speculative screen pre-warming while speaking), four thin serving-layer primitives are recommended:

1. **Priority & Preemptible Background Admission (`kv_priority`)**
   - Allow requests to carry `interrupt | interactive | background` priority.
   - Under `--concurrency 1`, an arriving `interactive` or `interrupt` turn immediately preempts any queued or in-flight `background` pre-warm request so speculative work never stalls user speech or emergency stop.
2. **Zero-Decode Prefill (`prefill_only: true`)**
   - When VAD detects `SpeechStart`, the client captures the active window's UIA projection and sends a `background` + `prefill_only` request to populate the target KV slot without wasting decode tokens.
   - Once transcription completes, the real turn appends only the spoken instruction and reuses the already-prefilled screen prefix.
3. **Pinned Anchor Slots & Explicit Eviction Telemetry**
   - Allow pinning core system-prompt anchor slots (`dive-fast`, `dive-compact`, `dive-agent`) so speculative or one-off visual turns only evict unpinned slots.
   - Report explicit eviction events and separated stage timings (queue, ViT encode, text/image prefill, decode, VRAM usage) keyed by client request ID.
4. **Session Prefix Fork & Token Rollback (`fork_session` / `rollback_tokens`)**
   - When the user steers mid-execution ("wait, search for X instead"), fork or roll back only the rejected final assistant turn while retaining the shared system prompt, observed screen state, and committed prior steps.
   - Rollback applies strictly to model KV state; already-dispatched OS actions are never replayed.
