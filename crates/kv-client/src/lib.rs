//! Unified multimodal LLM HTTP/SSE client (OpenAI-compatible Chat Completions,
//! OpenAI Responses, and Anthropic Messages) plus KVMem multi-lane / full-duplex
//! co-design protocol layer.

mod anthropic;
pub mod omni;
pub mod kvmem;
mod openai_responses;
pub mod protocol;

pub use kvmem::{
    format_error_chain, strip_json_fence, AgentAnchorInfo, ChatResult, KvMemClient, KvPriority,
    MetricsLive, MetricsResponse, PrefillResult, ScreenAnchorInfo, ServerCapabilities,
    StreamProgress, StreamTimeouts, ToolCall, TurnKvStats, Usage, AGENT_SEED_USER,
    COMPACT_SEED_USER, FAST_SEED_USER, LANE_AGENT, LANE_AGENT_A, LANE_AGENT_ANCHOR, LANE_AGENT_B,
    LANE_AGENT_LIVE, LANE_COMPACT, LANE_COMPACT_LIVE, LANE_FAST, LANE_REVIEW, LANE_SPEC,
    LANE_STEER, LANE_VISION,
};
pub use protocol::{is_loopback_url, join_endpoint_url, truncate_utf8, LlmApiMode};
pub use omni::AudioChunk;
