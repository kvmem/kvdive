//! Unified multimodal LLM HTTP/SSE client (OpenAI-compatible Chat Completions,
//! OpenAI Responses, and Anthropic Messages) plus KVMem multi-lane / full-duplex
//! co-design protocol layer.

mod anthropic;
pub mod kvmem;
pub mod minicpm_ws;
pub mod omni;
mod openai_responses;
pub mod presets;
pub mod protocol;

pub use kvmem::{
    format_error_chain, strip_json_fence, AgentAnchorInfo, ChatResult, KvMemClient, KvPriority,
    MetricsLive, MetricsResponse, PrefillResult, ScreenAnchorInfo, ServerCapabilities,
    StreamProgress, StreamTimeouts, ToolCall, TurnKvStats, Usage, AGENT_SEED_USER,
    COMPACT_SEED_USER, FAST_SEED_USER, LANE_AGENT, LANE_AGENT_A, LANE_AGENT_ANCHOR, LANE_AGENT_B,
    LANE_AGENT_LIVE, LANE_COMPACT, LANE_COMPACT_LIVE, LANE_DSL, LANE_FAST, LANE_REVIEW, LANE_SPEC,
    LANE_STEER, LANE_VISION,
};
pub use minicpm_ws::{
    decode_data_url_bytes, decode_omni_f32_24k_b64_to_wav, encode_f32_16k_b64,
    MiniCpmDuplexConfig, MiniCpmDuplexEvent, MiniCpmDuplexSession, MiniCpmDuplexUnit,
};
pub use omni::AudioChunk;
pub use presets::{
    api_key_env_vars_for_endpoint, find_provider_preset, infer_provider_preset, ProviderPreset,
    PROVIDER_PRESETS,
};
pub use protocol::{
    is_direct_local_or_private_url, is_loopback_url, is_unexpanded_env_placeholder,
    join_endpoint_url, truncate_utf8, LlmApiMode,
};
