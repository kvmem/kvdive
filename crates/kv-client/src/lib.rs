//! OpenAI-compatible HTTP client and KVMem multi-lane / full-duplex co-design protocol layer.

pub mod kvmem;

pub use kvmem::{
    strip_json_fence, AgentAnchorInfo, ChatResult, KvMemClient, KvPriority, LlmApiMode, MetricsLive,
    MetricsResponse, PrefillResult, ScreenAnchorInfo, ServerCapabilities, StreamProgress, ToolCall,
    TurnKvStats, Usage, AGENT_SEED_USER, COMPACT_SEED_USER, FAST_SEED_USER, LANE_AGENT,
    LANE_AGENT_LIVE, LANE_COMPACT, LANE_COMPACT_LIVE, LANE_FAST, LANE_REVIEW, LANE_SPEC,
    LANE_STEER, LANE_VISION,
};
