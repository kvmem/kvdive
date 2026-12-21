//! OpenAI-compatible HTTP client and KVMem multi-lane prefix-cache protocol layer.

pub mod kvmem;

pub use kvmem::{
    strip_json_fence, ChatResult, KvMemClient, MetricsLive, MetricsResponse, ToolCall, Usage,
    AGENT_SEED_USER, COMPACT_SEED_USER, FAST_SEED_USER, LANE_AGENT, LANE_COMPACT, LANE_FAST,
    LANE_REVIEW, LANE_SPEC, LANE_STEER, LANE_VISION,
};
