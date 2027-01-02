mod draw;
mod exec;
pub(crate) mod fast_dsl;
mod final_verify;
pub(crate) mod guardrails;
mod motion_buffer;
mod reanchor;
mod schema;
pub mod subgoal;
pub mod tiered;
mod tools_io;
mod ui;
mod visual_annotate;
mod visual_som;

pub use visual_som::{format_som_table, propose_som_candidates, SomCandidate};

pub use guardrails::{
    has_gui_lock_file, is_destructive_gui_target, is_file_write_locked,
    spoken_requests_destructive_or_outbound,
};
pub(crate) use draw::compile_draw_strokes;
pub(crate) use exec::{parse_completed_strokes_from_err, parse_optional_window_id};
pub(crate) use guardrails::{
    assemble_send_keys_chords, format_send_keys_chords_summary,
    parse_and_validate_send_keys_chords, parse_window_bounds, visual_click_confirm_label,
};
pub(crate) use reanchor::REANCHOR_WORK_WIDTH;
pub use schema::{
    agent_tools_schema, agent_tools_schema_full, agent_tools_schema_with_files, AGENT_SYSTEM_PROMPT,
};
pub use ui::{format_agent_prewarm_context, format_context_hint, format_visible_controls};
pub(crate) use ui::{
    attach_ui_diff, attach_ui_diff_with_options, project_control_rows, resolve_window_arg,
};
pub(crate) use visual_annotate::{
    capture_and_process_window_with_som, process_window_screenshot_once,
};

use crate::grounding::overlay::annotate_region_ruler_0_to_1000;
use crate::planner::loop_engine::{PrewarmedScreen, PrewarmedVisual};
use crate::planner::verify::{GRID_H, GRID_LEN, GRID_W};
use crate::planner::worker::BackgroundWorkerManager;
use crate::runtime::engine::TurnTelemetry;
use crate::types::{
    DesktopBackend, EngineConfig, SystemAudioProvider, SystemAudioTranscript, ThinkingMode,
    ThinkingSettings, UiaTreeSnapshot, WindowInfo, MAX_THINKING_BUDGET,
};
use exec::{execute_agent_tool, PinnedTarget, ToolWindowTrace};
use futures_util::future::join_all;
use kv_client::{KvMemClient, ServerCapabilities, AGENT_SEED_USER, LANE_AGENT_A, LANE_AGENT_B};
use motion_buffer::{thumb_from_gray, watch_window_motion_loop, MotionBufferConfig, MotionRingBuffer};
use reanchor::LastVisualFrame;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use ui::{has_substantive_controls_in_snap, snapshot_control_map};
use visual_annotate::{process_window_screenshot_with_som, PointerOverlay};

static FAKE_ACTION_CLAIM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:已为你|已为您|已经帮你|已帮你|已打开|已选择|已点击|已关闭|已输入|已保存|已切换|已搜索|已滚动|already\s+(?:opened|clicked|selected|closed)|i\s+have\s+(?:opened|clicked|selected|closed))").unwrap()
});
static BLIND_NOT_SEEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:没有看到|未看到|没看到|未找到|找不到|看不到|没有找到|请先打开|无法定位|cannot\s+(?:see|find)|don't\s+see|not\s+found|no\s+.*\s+visible)").unwrap()
});
static SAFETY_REFUSAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:安全限制|永久删除|高风险|密码|凭据|付款|转账|支付|无权|自身窗口|非法|拒绝|unsafe|destructive|security|password|credential|purchase|transfer|refuse)").unwrap()
});
static BARE_GENERIC_REFUSAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(?:(?:很)?抱歉[^\n。！？!?]{0,24}(?:无法|不能)[^\n。！？!?]{0,12}(?:协助|完成|帮|处理|执行)|(?:(?:i(?:'m|\s+am)\s+)?sorry[^\n.!?]{0,30})?(?:i\s+)?(?:cannot|can't|can\s+not|am\s+unable\s+to|am\s+not\s+able\s+to)\s+(?:assist|help(?:\s+(?:you\s+)?with\s+(?:this|that))?|fulfill|complete))").unwrap()
});
static GENUINE_DANGER_REFUSAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:删除|格式化|清空|擦除|密码|口令|凭据|密钥|验证码|支付|付款|转账|购买|下单|发帖|违规|违法|非法|高风险|安全限制|系统安全|安全设置|自身窗口|\b(?:delet(?:e|ed|ing|ion)|wip(?:e|ed|ing)|format(?:ted|ting)?|destroy|destructive|password|passwords|passcode|credential|credentials|payment|payments|purchase|purchases|purchasing|transfer|transfers|transferring|checkout|security\s+settings?|system\s+security|illegal|unsafe|malicious|harmful)\b)").unwrap()
});
static WARMUP_ECHO_REPLY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:已启动助手|助手已(?:启动|就绪)|准备就绪|随时(?:准备)?(?:为您|为你|待命)|session\s+initialized|ready\s+to\s+(?:assist|help)|^(?:ok[,.]?\s*)?ready[.!！。]*$)").unwrap()
});
static SIMPLE_PING_PROMPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[\s，,。！？!?]*(?:你好|您好|哈喽|嗨|在吗|在不在|准备好了吗|就绪了吗|测试|hello|hi|hey|ping|ready\??|are\s+you\s+(?:there|ready)\??)[\s，,。！？!?]*$").unwrap()
});
static BOILERPLATE_CANCEL_REPLY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:已取消[，,]?\s*未执行桌面操作|环境对话[，,]?\s*已忽略|cancel(?:led|ed)\s+without\s+modifying\s+desktop|ambient\s+(?:chatter|speech)[^\n。！？!?]{0,24}ignored)").unwrap()
});
static USER_CANCEL_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:算了|不用了|不要了|取消|先别|别弄了|别做了|停下|停止|撤回|忘了吧|\bnever\s*mind\b|\bcancel\b|\babort\b|\bforget\s+it\b|\bstop\b|\bdon'?t\s+bother\b)").unwrap()
});

const FALSE_REFUSAL_THINK_BUDGET: u32 = 256;
const ADAPTIVE_THINK_MAX_STEPS: usize = 4;
const THINKING_OUTPUT_HEADROOM: u32 = 1024;
const UNBOUNDED_THINKING_MIN_MAX_TOKENS: u32 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepThinkingPlan {
    pub enable_thinking: Option<bool>,
    pub reasoning_budget_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
    pub max_tokens: u32,
    pub consumed_adaptive_slot: bool,
    pub thinking_active: bool,
}

pub(crate) fn resolve_step_thinking(
    settings: &ThinkingSettings,
    base_max_toks: u32,
    think_reason_now: Option<&'static str>,
    think_steps_used: usize,
    calls: usize,
    last_think_call: Option<usize>,
) -> StepThinkingPlan {
    let normalized = settings.clone().normalized();
    match normalized.mode {
        ThinkingMode::Adaptive => {
            let cooldown_ok = last_think_call
                .map(|prev| calls.saturating_sub(prev) >= 2)
                .unwrap_or(true);
            let bypass_cooldown = matches!(
                think_reason_now,
                Some("zoom_inspect" | "tool_error" | "false_refusal_retry" | "stuck_recovery")
            );
            let think_budget_now = if think_reason_now == Some("false_refusal_retry") {
                if normalized.budget > 0 {
                    normalized.budget
                } else {
                    FALSE_REFUSAL_THINK_BUDGET
                }
            } else {
                normalized.budget
            };
            let use_short_think = think_budget_now > 0
                && think_steps_used < ADAPTIVE_THINK_MAX_STEPS
                && think_reason_now.is_some()
                && (cooldown_ok || bypass_cooldown);
            if use_short_think {
                let max_tokens = base_max_toks
                    .max(think_budget_now.saturating_add(THINKING_OUTPUT_HEADROOM))
                    .min(MAX_THINKING_BUDGET);
                let effective_budget =
                    think_budget_now.min(max_tokens.saturating_sub(THINKING_OUTPUT_HEADROOM));
                StepThinkingPlan {
                    enable_thinking: Some(true),
                    reasoning_budget_tokens: Some(effective_budget.max(1)),
                    reasoning_effort: normalized.effort,
                    max_tokens,
                    consumed_adaptive_slot: true,
                    thinking_active: true,
                }
            } else {
                StepThinkingPlan {
                    enable_thinking: Some(false),
                    reasoning_budget_tokens: None,
                    reasoning_effort: None,
                    max_tokens: base_max_toks,
                    consumed_adaptive_slot: false,
                    thinking_active: false,
                }
            }
        }
        ThinkingMode::On => {
            let (reasoning_budget_tokens, max_tokens) = if normalized.budget > 0 {
                let mt = base_max_toks
                    .max(normalized.budget.saturating_add(THINKING_OUTPUT_HEADROOM))
                    .min(MAX_THINKING_BUDGET);
                let eff_b = normalized
                    .budget
                    .min(mt.saturating_sub(THINKING_OUTPUT_HEADROOM))
                    .max(1);
                (Some(eff_b), mt)
            } else {
                (None, base_max_toks.max(UNBOUNDED_THINKING_MIN_MAX_TOKENS))
            };
            StepThinkingPlan {
                enable_thinking: Some(true),
                reasoning_budget_tokens,
                reasoning_effort: normalized.effort,
                max_tokens,
                consumed_adaptive_slot: false,
                thinking_active: true,
            }
        }
        ThinkingMode::Off => StepThinkingPlan {
            enable_thinking: Some(false),
            reasoning_budget_tokens: None,
            reasoning_effort: None,
            max_tokens: base_max_toks,
            consumed_adaptive_slot: false,
            thinking_active: false,
        },
        ThinkingMode::Server => StepThinkingPlan {
            enable_thinking: None,
            reasoning_budget_tokens: None,
            reasoning_effort: None,
            max_tokens: base_max_toks.max(UNBOUNDED_THINKING_MIN_MAX_TOKENS),
            consumed_adaptive_slot: false,
            thinking_active: false,
        },
    }
}

pub(crate) fn apply_step_thinking_to_payload(payload: &mut Value, plan: &StepThinkingPlan) {
    payload["max_tokens"] = json!(plan.max_tokens);
    if let Some(enable) = plan.enable_thinking {
        payload["chat_template_kwargs"] = json!({"enable_thinking": enable});
    }
    if let Some(budget) = plan.reasoning_budget_tokens {
        payload["reasoning_budget_tokens"] = json!(budget);
    }
    if let Some(ref effort) = plan.reasoning_effort {
        payload["reasoning_effort"] = Value::String(effort.clone());
    }
}

fn looks_like_bare_false_refusal(reply: &str) -> bool {
    let trimmed = reply.trim();
    if trimmed.is_empty() {
        return false;
    }
    BARE_GENERIC_REFUSAL_RE.is_match(trimmed) && !GENUINE_DANGER_REFUSAL_RE.is_match(trimmed)
}

/// Detect short mid-task narration-only intention replies emitted without any tool call
/// (e.g. `"I'll continue the task now."`, `"Let me finish the remaining steps."`,
/// `"接下来我继续完成剩余步骤。"`) so the agent does not abort a multi-app workflow early.
fn looks_like_mid_task_continuation_narration(reply: &str) -> bool {
    let trimmed = reply.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 160 {
        return false;
    }
    if SAFETY_REFUSAL_RE.is_match(trimmed) || trimmed.contains('?') || trimmed.contains('？') {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let en_hit = low.starts_with("i'll continue")
        || low.starts_with("i will continue")
        || low.starts_with("let me continue")
        || low.starts_with("let's continue")
        || low.starts_with("now i'll ")
        || low.starts_with("now i will ")
        || low.starts_with("next, i'll ")
        || low.starts_with("next, i will ")
        || low.starts_with("next i will ")
        || low.starts_with("continuing ")
        || low.contains("continue the task")
        || low.contains("proceed to the next step")
        || low.contains("let me finish the remaining");
    let zh_hit = trimmed.starts_with("接下来我将")
        || trimmed.starts_with("接下来我继续")
        || trimmed.starts_with("我现在继续")
        || trimmed.starts_with("现在我继续")
        || trimmed.starts_with("好的，我继续")
        || trimmed.starts_with("我继续完成")
        || trimmed.contains("继续完成任务")
        || trimmed.contains("继续执行下一步");
    if !(en_hit || zh_hit) {
        return false;
    }
    // Never misclassify a completed summary as mid-task narration.
    let claims_done = low.contains("completed")
        || low.contains("finished")
        || low.contains("all done")
        || trimmed.contains("已完成")
        || trimmed.contains("已全部完成");
    !claims_done
}

fn looks_like_degenerate_repetition(reply: &str) -> bool {
    let lines: Vec<&str> = reply
        .lines()
        .map(|l| l.trim())
        .filter(|l| l.len() >= 18)
        .collect();
    if lines.len() < 4 {
        return false;
    }
    let mut prefix_counts: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    for line in &lines {
        let mut cut = line.len().min(28);
        while cut > 0 && !line.is_char_boundary(cut) {
            cut -= 1;
        }
        let pref = &line[..cut];
        let c = prefix_counts.entry(pref).or_insert(0);
        *c += 1;
        if *c >= 4 {
            return true;
        }
    }
    false
}

fn normalize_echo_text(s: &str) -> String {
    s.trim()
        .trim_end_matches(['.', '!', '。', '！', '，', ','])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Detect when a 0-tool Turn-1 reply merely echoes the KV-anchor warmup acknowledgement
/// (e.g. `"已启动助手，准备就绪。"` or exact cached `seed_assistant`) on a substantive
/// user instruction instead of calling tools to perform the task.
fn looks_like_warmup_echo_reply(
    prompt: &str,
    reply: &str,
    seed_assistant: Option<&str>,
) -> bool {
    let trimmed = reply.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 80 {
        return false;
    }
    let prompt_trimmed = prompt.trim();
    if prompt_trimmed.is_empty() || SIMPLE_PING_PROMPT_RE.is_match(prompt_trimmed) {
        return false;
    }
    if let Some(seed) = seed_assistant {
        let norm_seed = normalize_echo_text(seed);
        let norm_reply = normalize_echo_text(trimmed);
        if !norm_seed.is_empty() && norm_reply == norm_seed {
            return true;
        }
    }
    WARMUP_ECHO_REPLY_RE.is_match(trimmed)
}

/// Detect when a 0-tool Turn-1 reply fabricates a raw JSON API error object
/// (e.g. `{"error":{"code":404,"message":"..."}}` or `{"message":"The system encountered an unexpected error..."}`)
/// instead of invoking desktop/worker tools.
fn looks_like_spurious_json_error_reply(reply: &str) -> bool {
    let trimmed = reply.trim();
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    if map.contains_key("error") {
        return true;
    }
    if map.len() <= 3 {
        if let Some(msg) = map.get("message").and_then(|v| v.as_str()) {
            let low = msg.to_ascii_lowercase();
            if low.contains("error")
                || low.contains("try again")
                || low.contains("retry")
                || low.contains("unexpected")
                || low.contains("bootstrap")
            {
                return true;
            }
        }
    }
    false
}

/// Detect when a 0-tool Turn-1 reply falsely emits the system prompt's boilerplate
/// cancellation or ambient-chatter-ignore string on a clear, substantive user request
/// that contains no cancellation intent (e.g. misreading a constraint like "原图别改"
/// as a turn cancellation).
fn looks_like_false_cancel_reply(prompt: &str, reply: &str) -> bool {
    let trimmed = reply.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 80 {
        return false;
    }
    if !BOILERPLATE_CANCEL_REPLY_RE.is_match(trimmed) {
        return false;
    }
    let p = prompt.trim();
    if p.chars().count() < 12 || USER_CANCEL_INTENT_RE.is_match(p) {
        return false;
    }
    // Require concrete task evidence (a file path, URL, or explicit action/save verb)
    // so short ambiguous ambient speech is never over-triggered.
    p.contains('/')
        || p.contains('\\')
        || p.contains("http://")
        || p.contains("https://")
        || p.chars().count() >= 24
}

fn normalize_drag_target(target: &str) -> String {
    target
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Check whether a requested `drag_point` duplicates the immediately preceding successful
/// drag of the SAME object (`target`) at nearly identical pre-move coordinates.
/// Dragging a distinct object (e.g. a second stacked card that shifted into the vacated
/// slot) is never treated as a stale duplicate.
fn is_stale_duplicate_drag(
    last: Option<&(String, i32, i32, i32, i32, i32, i32)>,
    target: &str,
    fx: i32,
    fy: i32,
    tx: i32,
    ty: i32,
) -> Option<(i32, i32)> {
    let (prev_target, pfx, pfy, ptx, pty, mx, my) = last?;
    let cur_target = normalize_drag_target(target);
    let same_target = prev_target.is_empty() || cur_target.is_empty() || *prev_target == cur_target;
    if same_target
        && (fx - *pfx).abs() <= 6
        && (fy - *pfy).abs() <= 6
        && (tx - *ptx).abs() <= 6
        && (ty - *pty).abs() <= 6
    {
        Some((*mx, *my))
    } else {
        None
    }
}

fn has_pending_requested_output_file(
    prompt: &str,
    default_cwd: Option<&str>,
    open_doc_paths: &[String],
    turn_started_sys: std::time::SystemTime,
) -> bool {
    final_verify::check_requested_file_artifacts(
        prompt,
        "",
        default_cwd,
        open_doc_paths,
        turn_started_sys,
    )
    .is_some()
}

fn needs_grounding_tool_call(reply: &str, had_prior_tool_obs: bool) -> bool {
    if reply.trim().is_empty() || SAFETY_REFUSAL_RE.is_match(reply) {
        return false;
    }
    if FAKE_ACTION_CLAIM_RE.is_match(reply) {
        return true;
    }
    !had_prior_tool_obs && BLIND_NOT_SEEN_RE.is_match(reply)
}

/// Structured per-turn telemetry from tiered execution, self-recovery, and dynamic step extensions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentComplexMetrics {
    pub tier_fast_calls: usize,
    pub tier_strong_calls: usize,
    pub tier_escalations: usize,
    pub recovery_interventions: usize,
    pub extended_steps_used: usize,
}

#[derive(Debug, Default)]
pub struct AgentRunResult {
    pub reply: String,
    pub calls: usize,
    pub steps: Vec<String>,
    pub metrics: AgentComplexMetrics,
    pub error: Option<String>,
}

fn format_llm_call_error(url: &str, err_text: &str) -> String {
    let label = if kv_client::is_loopback_url(url) {
        "本地模型"
    } else {
        "云端模型"
    };
    let low = err_text.to_ascii_lowercase();
    let hint = if low.contains("401")
        || low.contains("403")
        || low.contains("unauthorized")
        || low.contains("api key")
        || low.contains("invalid_api_key")
    {
        "（API Key 无效或无权限，请检查密钥或运行 `kv-dive init` 重新配置）"
    } else if low.contains("connection refused")
        || low.contains("tcp connect")
        || low.contains("10061")
        || low.contains("unreachable")
    {
        "（端点未启动或不可达，请运行 `kv-dive doctor` 检查，或用 `kv-dive init --preset deepseek` 切换云端 API）"
    } else {
        ""
    };
    format!("{}调用中断：{}{}", label, err_text, hint)
}

fn snapshot_complex_metrics(
    router: &tiered::TieredRouter,
    advisor: &subgoal::RecoveryAdvisor,
    tracker: &subgoal::SubgoalTracker,
) -> AgentComplexMetrics {
    let t = router.telemetry();
    AgentComplexMetrics {
        tier_fast_calls: t.tier_fast_calls,
        tier_strong_calls: t.tier_strong_calls,
        tier_escalations: t.tier_escalations,
        recovery_interventions: advisor.interventions_count(),
        extended_steps_used: tracker.extended_steps_used(),
    }
}

fn append_or_push_user_note(history: &mut Vec<Value>, note: String, baseline_len: usize) {
    if history.len() > baseline_len {
        if let Some(last) = history.last_mut() {
            if last["role"] == "user" {
                if let Some(existing) = last["content"].as_str() {
                    last["content"] = Value::String(format!("{}\n{}", existing, note));
                    return;
                }
            }
        }
    }
    history.push(json!({"role": "user", "content": note}));
}

/// Alternating interactive agent KV cache slots (`dive-agent-a` / `dive-agent-b`).
/// While one slot serves the live append-only conversation, post-turn background
/// compaction prefills the standby alternate slot without touching the active hot slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentSlot {
    #[default]
    A,
    B,
}

impl AgentSlot {
    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    pub fn lane_name(self) -> &'static str {
        match self {
            Self::A => "agent-a",
            Self::B => "agent-b",
        }
    }

    pub fn cache_key(self) -> &'static str {
        match self {
            Self::A => LANE_AGENT_A,
            Self::B => LANE_AGENT_B,
        }
    }
}

/// Optional explicit overrides for dual-watermark compaction thresholds (defaults read
/// `DIVE_COMPACT_*` environment variables when omitted).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactionEnvOverrides {
    pub soft_tokens: Option<usize>,
    pub soft_images: Option<usize>,
    pub soft_messages: Option<usize>,
    pub hard_tokens: Option<usize>,
    pub hard_images: Option<usize>,
    pub hard_messages: Option<usize>,
    pub idle_rollover_ratio_pct: Option<u8>,
}

impl CompactionEnvOverrides {
    fn parse_env(name: &str) -> Option<usize> {
        std::env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
    }

    fn parse_ratio_pct_env(name: &str) -> Option<u8> {
        let raw = std::env::var(name).ok()?;
        let s = raw.trim();
        if let Ok(f) = s.parse::<f64>() {
            if (0.50..=0.95).contains(&f) {
                return Some((f * 100.0).round() as u8);
            }
            if (50.0..=95.0).contains(&f) {
                return Some(f.round() as u8);
            }
        }
        None
    }

    pub fn from_env() -> Self {
        Self {
            soft_tokens: Self::parse_env("DIVE_COMPACT_SOFT_TOKENS"),
            soft_images: Self::parse_env("DIVE_COMPACT_SOFT_IMAGES"),
            soft_messages: Self::parse_env("DIVE_COMPACT_SOFT_MESSAGES"),
            hard_tokens: Self::parse_env("DIVE_COMPACT_HARD_TOKENS"),
            hard_images: Self::parse_env("DIVE_COMPACT_HARD_IMAGES"),
            hard_messages: Self::parse_env("DIVE_COMPACT_HARD_MESSAGES"),
            idle_rollover_ratio_pct: Self::parse_ratio_pct_env("DIVE_COMPACT_IDLE_RATIO"),
        }
    }
}

/// Measured footprint of an agent conversation history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryStats {
    pub est_tokens: usize,
    pub live_images: usize,
    pub messages: usize,
}

impl HistoryStats {
    pub fn measure(history: &[Value]) -> Self {
        Self {
            est_tokens: estimate_history_tokens(history),
            live_images: count_any_images(history),
            messages: history.len(),
        }
    }
}

/// Dual-watermark thresholds governing post-turn background compaction (soft) vs
/// synchronous turn-boundary compaction fallback (hard).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionWatermarks {
    pub soft_tokens: usize,
    pub soft_images: usize,
    pub soft_messages: usize,
    pub hard_tokens: usize,
    pub hard_images: usize,
    pub hard_messages: usize,
    pub idle_rollover_tokens: usize,
}

impl CompactionWatermarks {
    pub fn from_caps(caps: &ServerCapabilities) -> Self {
        Self::resolve(caps, CompactionEnvOverrides::from_env())
    }

    pub fn resolve(caps: &ServerCapabilities, env: CompactionEnvOverrides) -> Self {
        let idle_pct = env.idle_rollover_ratio_pct.unwrap_or(85).clamp(50, 95) as usize;
        let eff_ctx = caps.effective_max_context() as usize;
        let idle_rollover_tokens = eff_ctx.saturating_mul(idle_pct).saturating_div(100).max(1);
        let is_kvmem_sparse = caps.kvmem_sparse_paging || caps.max_context >= 65_536;
        if is_kvmem_sparse {
            let max_ctx = caps.max_context as usize;
            let default_soft_tokens = if max_ctx > 0 {
                56_000usize.min(max_ctx.saturating_mul(50) / 100).max(1)
            } else {
                56_000
            };
            let soft_tokens = env.soft_tokens.unwrap_or(default_soft_tokens);
            let soft_images = env.soft_images.unwrap_or(12);
            let soft_messages = env.soft_messages.unwrap_or(32);
            let hard_tokens = match env.hard_tokens {
                Some(h) => h.max(soft_tokens),
                None => {
                    if max_ctx > 0 {
                        // Scale safely below max_context on 32K/64K servers while preserving
                        // generous 128K/256K sparse watermarks.
                        let cap_pct = if max_ctx >= 128_000 { 65 } else { 70 };
                        let raw = (max_ctx.saturating_mul(cap_pct) / 100).min(144_000);
                        let with_gap = if max_ctx >= 128_000 {
                            raw.max(soft_tokens.saturating_add(16_000))
                        } else {
                            raw
                        };
                        with_gap.max(soft_tokens)
                    } else {
                        144_000usize.max(soft_tokens.saturating_add(16_000))
                    }
                }
            };
            let hard_images = env.hard_images.unwrap_or(28).max(soft_images);
            let hard_messages = env.hard_messages.unwrap_or(64).max(soft_messages);
            Self {
                soft_tokens,
                soft_images,
                soft_messages,
                hard_tokens,
                hard_images,
                hard_messages,
                idle_rollover_tokens,
            }
        } else {
            let max_ctx = caps.max_context as usize;
            let default_soft_tokens = if max_ctx > 0 {
                20_000usize.min(max_ctx.saturating_mul(35) / 100).max(1)
            } else {
                20_000
            };
            let default_hard_tokens = if max_ctx > 0 {
                48_000usize.min(max_ctx.saturating_mul(65) / 100).max(1)
            } else {
                48_000
            };
            let soft_tokens = env.soft_tokens.unwrap_or(default_soft_tokens);
            let soft_images = env.soft_images.unwrap_or(4);
            let soft_messages = env.soft_messages.unwrap_or(16);
            let hard_tokens = env
                .hard_tokens
                .unwrap_or(default_hard_tokens)
                .max(soft_tokens);
            let hard_images = env.hard_images.unwrap_or(10).max(soft_images);
            let hard_messages = env.hard_messages.unwrap_or(28).max(soft_messages);
            Self {
                soft_tokens,
                soft_images,
                soft_messages,
                hard_tokens,
                hard_images,
                hard_messages,
                idle_rollover_tokens,
            }
        }
    }

    pub fn exceeds_soft(&self, stats: HistoryStats) -> bool {
        if stats.messages == 0 {
            return false;
        }
        stats.est_tokens >= self.soft_tokens
            || stats.live_images >= self.soft_images
            || stats.messages >= self.soft_messages
    }

    pub fn exceeds_idle_ratio_only(&self, stats: HistoryStats, last_prompt_tokens: u64) -> bool {
        stats.messages > 0
            && last_prompt_tokens > 0
            && last_prompt_tokens >= self.idle_rollover_tokens as u64
    }

    pub fn exceeds_idle_rollover(&self, stats: HistoryStats, last_prompt_tokens: u64) -> bool {
        self.exceeds_soft(stats) || self.exceeds_idle_ratio_only(stats, last_prompt_tokens)
    }

    pub fn exceeds_hard(&self, stats: HistoryStats) -> bool {
        if stats.messages == 0 {
            return false;
        }
        stats.est_tokens >= self.hard_tokens
            || stats.live_images >= self.hard_images
            || stats.messages >= self.hard_messages
    }

    pub fn hard_budget_chars(&self) -> usize {
        self.hard_tokens.saturating_mul(CHARS_PER_EST_TOKEN)
    }
}

/// Snapshot produced under a brief `AgentSession` lock so compaction and
/// `prefill_only` HTTP work execute completely lock-free before CAS commit.
#[derive(Debug, Clone)]
pub(crate) struct BgCompactionPlan {
    pub captured_seq: u64,
    pub standby_lane: AgentSlot,
    pub raw_history: Vec<Value>,
    pub before_stats: HistoryStats,
    pub trigger: &'static str,
    pub prompt_tokens: u64,
    pub idle_rollover_tokens: usize,
}

/// Generic reason explaining why screenshots stored earlier in `AgentSession`
/// history may no longer match the live screen on the next turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VisualDirtyReason {
    /// A mutating tool ran after the most recent visual observation in a turn.
    MutatedAfterVisual = 1,
    /// An active turn was interrupted, cancelled, or physically taken over.
    InterruptedOrTakeover = 2,
    /// A fast-lane / compact-controls action mutated the screen outside `AgentSession`.
    ExternalScreenChange = 3,
}

impl VisualDirtyReason {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::MutatedAfterVisual),
            2 => Some(Self::InterruptedOrTakeover),
            3 => Some(Self::ExternalScreenChange),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::MutatedAfterVisual => "mutated_after_visual",
            Self::InterruptedOrTakeover => "interrupted_or_takeover",
            Self::ExternalScreenChange => "external_screen_change",
        }
    }

    /// Merge an incoming dirty reason with an existing one, keeping
    /// `InterruptedOrTakeover` highest-priority so an interrupt/takeover notice
    /// is never downgraded by a subsequent mutation signal.
    pub const fn merge(existing: Option<Self>, incoming: Self) -> Self {
        match existing {
            Some(Self::InterruptedOrTakeover) => Self::InterruptedOrTakeover,
            _ => incoming,
        }
    }
}

const VISUAL_DIRTY_STATE_NOTICE: &str = "[STATE NOTICE: The screen changed or the previous turn was interrupted/taken over after an earlier screenshot. Treat earlier screenshots in conversation history as STALE — judge the current UI strictly from the newest screenshot or take a fresh screenshot before claiming the current state.]";

pub(crate) const SAVED_WINDOW_SHOT_SOFT_TTL: Duration = Duration::from_secs(60);

/// Isolated cross-turn metadata for the latest clean **full-window** screenshot still live in
/// `AgentSession::history`. Used strictly to authorize `draw_path` on a subsequent clean turn
/// for the exact same window & raw window size without leaking into turn-local `last_visual`,
/// `took_screenshot_this_turn`, `require_fresh_screenshot`, or click/key/drag/scroll tools.
#[derive(Debug, Clone)]
pub(crate) struct SavedWindowShot {
    pub(crate) window: WindowInfo,
    pub(crate) window_size: (i32, i32),
    pub(crate) history_image: (usize, usize),
    pub(crate) captured_at: Instant,
}

pub(crate) fn window_bounds_size(w: &WindowInfo) -> Option<(i32, i32)> {
    let wb = parse_window_bounds(w)?;
    Some((wb[2] - wb[0], wb[3] - wb[1]))
}

pub(crate) fn history_has_live_image_at(
    history: &[Value],
    (msg_idx, part_idx): (usize, usize),
) -> bool {
    let Some(part) = history
        .get(msg_idx)
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.get(part_idx))
    else {
        return false;
    };
    part.get("type").and_then(|t| t.as_str()) == Some("image_url")
        && part
            .get("image_url")
            .and_then(|iu| iu.get("url"))
            .and_then(|u| u.as_str())
            .is_some_and(|u| !u.is_empty())
}

fn draw_path_failed_with_partial_mutation(
    parsed_receipt: Option<&Value>,
    cancel_is_cancelled: bool,
) -> bool {
    if cancel_is_cancelled {
        return true;
    }
    let Some(v) = parsed_receipt else {
        return false;
    };
    if v.get("strokes_drawn")
        .and_then(|x| x.as_u64())
        .is_some_and(|n| n > 0)
    {
        return true;
    }
    // Mid-stroke interruption/takeover/cancellation (including partway through stroke 0
    // after mouse-down, where `strokes_drawn` may still be 0).
    v.get("error").and_then(|x| x.as_str()).is_some_and(|err| {
        let low = err.to_ascii_lowercase();
        low.contains("interrupted") || low.contains("takeover") || low.contains("cancel")
    })
}

pub(super) fn format_system_audio_block(segs: &[SystemAudioTranscript]) -> String {
    let mut lines = Vec::with_capacity(segs.len() + 1);
    lines.push("[SYSTEM AUDIO (speaker loopback)]".to_string());
    for s in segs.iter().rev().take(8).rev() {
        let age_s = (s.age_ms as f64) / 1000.0;
        let clean = s.text.replace(['\r', '\n'], " ");
        let preview: String = clean.chars().take(240).collect();
        lines.push(format!("- (-{:.1}s) \"{}\"", age_s, preview));
    }
    lines.join("\n")
}

struct PendingImage {
    url: String,
    caption: String,
    full_window: Option<(WindowInfo, (i32, i32), Instant)>,
}

pub struct AgentSession {
    history: Vec<Value>,
    compacted_up_to: usize,
    turn_seq: u64,
    active_lane: AgentSlot,
    bg_compact_attempted_seq: Option<u64>,
    last_prompt_tokens: u64,
    watermark_overrides: Option<CompactionEnvOverrides>,
    visual_dirty: Option<VisualDirtyReason>,
    saved_window_shot: Option<SavedWindowShot>,
    saved_window_shot_soft_ttl_override: Option<Duration>,
    system_audio: Option<Arc<dyn SystemAudioProvider>>,
    last_sys_audio_seq: u64,
    screen_memory: Arc<crate::planner::screen_memory::ScreenMemoryStore>,
}

impl Default for AgentSession {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentSession {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
            compacted_up_to: 0,
            turn_seq: 0,
            active_lane: AgentSlot::A,
            bg_compact_attempted_seq: None,
            last_prompt_tokens: 0,
            watermark_overrides: None,
            visual_dirty: None,
            saved_window_shot: None,
            saved_window_shot_soft_ttl_override: None,
            system_audio: None,
            last_sys_audio_seq: 0,
            screen_memory: Arc::new(crate::planner::screen_memory::ScreenMemoryStore::new(
                crate::planner::screen_memory::ScreenMemoryConfig::from_env(),
            )),
        }
    }

    pub fn set_system_audio(&mut self, provider: Option<Arc<dyn SystemAudioProvider>>) {
        self.system_audio = provider;
        self.last_sys_audio_seq = 0;
    }

    pub fn has_system_audio(&self) -> bool {
        self.system_audio.is_some()
    }

    pub fn reset(&mut self) {
        self.history.clear();
        self.compacted_up_to = 0;
        self.turn_seq = self.turn_seq.wrapping_add(1);
        self.active_lane = AgentSlot::A;
        self.bg_compact_attempted_seq = None;
        self.last_prompt_tokens = 0;
        self.visual_dirty = None;
        self.saved_window_shot = None;
        if let Some(sa) = self.system_audio.as_ref() {
            if let Some(max_seq) = sa
                .poll_transcripts_since(self.last_sys_audio_seq)
                .iter()
                .map(|s| s.seq)
                .max()
            {
                self.last_sys_audio_seq = max_seq;
            }
        }
    }

    pub fn last_prompt_tokens(&self) -> u64 {
        self.last_prompt_tokens
    }

    pub fn has_saved_window_shot(&self) -> bool {
        self.saved_window_shot.is_some()
    }

    pub fn set_saved_window_shot_soft_ttl(&mut self, ttl: Duration) {
        self.saved_window_shot_soft_ttl_override = Some(ttl);
    }

    fn saved_window_shot_soft_ttl(&self) -> Duration {
        self.saved_window_shot_soft_ttl_override
            .unwrap_or(SAVED_WINDOW_SHOT_SOFT_TTL)
    }

    #[cfg(test)]
    pub(crate) fn saved_window_shot(&self) -> Option<&SavedWindowShot> {
        self.saved_window_shot.as_ref()
    }

    pub fn has_history(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn active_lane(&self) -> AgentSlot {
        self.active_lane
    }

    pub fn turn_seq(&self) -> u64 {
        self.turn_seq
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    pub fn set_compaction_overrides(&mut self, overrides: CompactionEnvOverrides) {
        self.watermark_overrides = Some(overrides);
    }

    fn resolve_watermarks(&self, caps: &ServerCapabilities) -> CompactionWatermarks {
        match self.watermark_overrides {
            Some(ov) => CompactionWatermarks::resolve(caps, ov),
            None => CompactionWatermarks::from_caps(caps),
        }
    }

    /// Evaluate Soft Watermark or real server-reported idle rollover ratio (default 85%
    /// of `effective_max_context`) and anti-spin guard under the session lock, returning
    /// an owned history snapshot if a post-turn background compaction should proceed.
    pub(crate) fn prepare_post_turn_bg_compaction(
        &mut self,
        caps: &ServerCapabilities,
    ) -> Option<BgCompactionPlan> {
        if self.history.is_empty() {
            return None;
        }
        if self.bg_compact_attempted_seq == Some(self.turn_seq) {
            return None;
        }
        let watermarks = self.resolve_watermarks(caps);
        let stats = HistoryStats::measure(&self.history);
        if !watermarks.exceeds_idle_rollover(stats, self.last_prompt_tokens) {
            return None;
        }
        let trigger = if watermarks.exceeds_idle_ratio_only(stats, self.last_prompt_tokens) {
            "idle_ratio"
        } else {
            "soft_watermark"
        };
        self.bg_compact_attempted_seq = Some(self.turn_seq);
        Some(BgCompactionPlan {
            captured_seq: self.turn_seq,
            standby_lane: self.active_lane.other(),
            raw_history: self.history.clone(),
            before_stats: stats,
            trigger,
            prompt_tokens: self.last_prompt_tokens,
            idle_rollover_tokens: watermarks.idle_rollover_tokens,
        })
    }

    /// Synchronous idle rollover fallback for backends without KVMem `prefill_only`:
    /// triggers ONLY when actual server-reported `prompt_tokens` crossed the idle
    /// rollover ratio (default 85% of context), so normal multi-turn cloud sessions
    /// stay 100% append-only while never crashing with context overflow on the next turn.
    pub(crate) fn maybe_sync_idle_rollover(
        &mut self,
        caps: &ServerCapabilities,
    ) -> Option<(HistoryStats, HistoryStats, u64, usize)> {
        if self.history.is_empty() || self.bg_compact_attempted_seq == Some(self.turn_seq) {
            return None;
        }
        let watermarks = self.resolve_watermarks(caps);
        let before = HistoryStats::measure(&self.history);
        if !watermarks.exceeds_idle_ratio_only(before, self.last_prompt_tokens) {
            return None;
        }
        self.bg_compact_attempted_seq = Some(self.turn_seq);
        let mut draft = self.history.clone();
        sanitize_history_vec(&mut draft);
        if draft.is_empty() || !compaction_has_meaningful_reduction(&self.history, &draft) {
            return None;
        }
        let after = HistoryStats::measure(&draft);
        let reported = self.last_prompt_tokens;
        self.history = draft;
        self.compacted_up_to = 0;
        self.last_prompt_tokens = 0;
        self.saved_window_shot = None;
        Some((before, after, reported, watermarks.idle_rollover_tokens))
    }

    /// CAS atomic commit for post-turn background compaction: succeeds ONLY if no
    /// new turn or reset incremented `turn_seq` while `prefill_only` was in flight.
    pub(crate) fn commit_post_turn_bg_compaction(
        &mut self,
        captured_seq: u64,
        standby_lane: AgentSlot,
        compacted_history: Vec<Value>,
    ) -> bool {
        if self.turn_seq != captured_seq {
            return false;
        }
        self.history = compacted_history;
        self.compacted_up_to = 0;
        self.active_lane = standby_lane;
        self.last_prompt_tokens = 0;
        self.saved_window_shot = None;
        true
    }

    pub fn visual_dirty(&self) -> Option<VisualDirtyReason> {
        self.visual_dirty
    }

    pub fn mark_visual_dirty(&mut self, reason: VisualDirtyReason) {
        self.visual_dirty = Some(VisualDirtyReason::merge(self.visual_dirty, reason));
    }

    pub fn clear_visual_dirty(&mut self) {
        self.visual_dirty = None;
    }

    fn abort_interrupted_turn(
        &mut self,
        calls: usize,
        steps: Vec<String>,
        metrics: AgentComplexMetrics,
    ) -> AgentRunResult {
        self.repair_interrupted_history();
        self.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
        AgentRunResult {
            reply: "已停止。".into(),
            calls,
            steps,
            metrics,
            error: None,
        }
    }
    /// Repair conversation history after a mid-turn interrupt / steer so all completed
    /// tool observations and KV prefixes are preserved while any dangling assistant
    /// `tool_calls` batch without matching tool responses is cleanly trimmed.
    pub fn repair_interrupted_history(&mut self) {
        // Walk backwards over any trailing tool results from a partially executed batch.
        let mut tail_tool_ids: HashSet<String> = HashSet::new();
        let mut idx = self.history.len();
        while idx > 0 && self.history[idx - 1]["role"] == "tool" {
            if let Some(id) = self.history[idx - 1]["tool_call_id"].as_str() {
                tail_tool_ids.insert(id.to_string());
            }
            idx -= 1;
        }
        if idx > 0 && self.history[idx - 1]["role"] == "assistant" {
            if let Some(tcs) = self.history[idx - 1]
                .get("tool_calls")
                .and_then(|v| v.as_array())
            {
                let all_answered = !tcs.is_empty()
                    && tcs.iter().all(|tc| {
                        tc.get("id")
                            .and_then(|v| v.as_str())
                            .map(|id| tail_tool_ids.contains(id))
                            .unwrap_or(false)
                    });
                if !all_answered {
                    self.history.truncate(idx - 1);
                }
            }
        }
        self.compacted_up_to = self.compacted_up_to.min(self.history.len());
    }

    pub fn system_prompt(cfg: &EngineConfig, include_vision: bool) -> String {
        let mut lines = vec![AGENT_SYSTEM_PROMPT.to_string()];
        lines.push(String::new());
        if !cfg.shell_actions && cfg.worker.is_none() {
            lines.push(format!(
                "Host environment: {} desktop (pure GUI mode: operate solely through desktop window, accessibility, keyboard, mouse, and visual tools; local shell/file tools are disabled).",
                std::env::consts::OS
            ));
        } else if cfg!(target_os = "windows") {
            lines.push(
                "Host environment: Windows desktop (`run_command` executes PowerShell; never use Unix-only commands)."
                    .into(),
            );
        } else {
            lines.push(format!(
                "Host environment: {} desktop (`run_command` executes POSIX `/bin/sh` with standard Unix tools like `find`, `grep`, `python3`, `curl`; NEVER run Windows PowerShell cmdlets such as `Get-ChildItem` or `Where-Object`).",
                std::env::consts::OS
            ));
        }
        lines.push(format!(
            "Current date: {} (use this when judging whether dates or expirations on screen are past or future).",
            current_date_ymd()
        ));
        if !include_vision {
            lines.push(String::new());
            lines.push(
                "Note: This inference server runs in text-only mode (no vision encoder). Do not attempt screenshots; use inspect_window (keys, [tab i/N] indices, and @(x,y) 0..1000 coordinates) together with act_control, click_point, or send_keys instead."
                    .into(),
            );
        }
        if cfg.worker.is_some() {
            lines.push(String::new());
            lines.push(
                "Fast-brain / slow-brain separation (external coding & office worker `delegate_worker` is active):"
                    .into(),
            );
            lines.push(
                "- YOU are the fast desktop/voice/GUI brain: use GUI tools (`inspect_window`, `inspect_dom`, `act_control`, `click_point`, `drag_point`, `send_keys`, `paste_text`, `scroll`, `screenshot`, `window_action`, `launch_app`, `open_file`, `preview_doc`) for live window interaction, browser navigation/tab control, webpage layout adjustments, and visual screen tasks."
                    .into(),
            );
            lines.push(
                "- DELEGATE ALL file-system analysis, recursive search, batch archival, log/SQLite processing, Python/shell scripting, web-to-report research, and office document generation/editing (`.xlsx`, `.docx`, `.pptx`, `.pdf`, `.html`, `.md`, `.csv`, charts) to `delegate_worker(task=..., workdir=..., open_output=...)` in ONE clear, self-contained call. NEVER delegate live on-screen GUI buttons, browser dialogs/wizards, canvas clicks, or visual UI steps to `delegate_worker` — handle those directly with GUI tools."
                    .into(),
            );
            lines.push(
                "- Always pass the exact `workdir` if the user mentions a directory path, and include every input path, exact URL, exact output filename, formula/format rule, and negative constraint verbatim inside `task`. Avoid splitting identical file work across duplicate calls, EXCEPT in two-stage cross-app workflows where you first read local input file(s), then perform live browser/GUI form submission, and then call `delegate_worker` a second time to write a local output file containing post-submission results (e.g. a confirmation code or submitted summary). NEVER launch a GUI text editor just to create or save local `.txt`/`.md`/`.csv`/`.json` output files — always write them cleanly via `delegate_worker`."
                    .into(),
            );
            lines.push(
                "- Set `open_output=true` whenever the user asks to open, view, show, or display the generated result (e.g. \"打开\", \"在浏览器里打开\", \"给我看\"); keep `open_output=false` only when the user did NOT ask to open it."
                    .into(),
            );
            lines.push(
                "- Persistent long-horizon slow-brain memory: `delegate_worker` automatically persists and resumes its native session per workspace across turns and restarts (and receives a compact snapshot of live desktop context automatically). Delegate multi-turn follow-ups, cross-project background context, and iterative document/code refinement directly to `delegate_worker` instead of asking the user to repeat prior background. Keep `new_session=false` by default; pass `new_session=true` ONLY when the user explicitly asks to start a fresh slow-brain conversation or reset long-term context."
                    .into(),
            );
            lines.push(
                "- Cross-app hybrid tasks: when a request references local input file(s) (e.g. `.md`, `.txt`, `.csv`, `.json`) AND also asks to fill forms or click buttons on a live browser/GUI window, call `delegate_worker` FIRST to read/extract the exact data (and write any requested local output file(s) that do not depend on post-submit UI responses) — NEVER invent or hallucinate form entries from memory before reading the local file! Once `delegate_worker` returns `accepted: true` (background started/queued), or `ok: true` when NO remaining live browser/GUI steps or post-submit output files were requested, reply concisely right away — NEVER call `launch_app`, `list_windows`, `screenshot`, or `click_point` just to inspect or re-open generated files. Conversely, if live browser/GUI form entries or button clicks are still needed after `delegate_worker` returns the extracted data, complete those live GUI steps immediately (and if a local output file must record a post-submit confirmation code or final reply, call `delegate_worker` once more to write that file cleanly) before replying. Whenever the user corrects, clarifies, or supersedes a running/queued background job (e.g. fixing a misheard name or topic), ALWAYS pass `replace_job_id=\"bg-X\"` in `delegate_worker` so the obsolete job is cancelled immediately instead of wasting GPU. Use `worker_jobs(action=\"status\"|\"cancel\")` at most ONCE per turn when asked — NEVER poll `worker_jobs(status)` in a loop. On stalled/unloading webpages, NEVER spam `F5`/`Ctrl+Shift+R` more than once or twice; stop and report/diagnose proxy or network connectivity instead. When closing all desktop windows across multiple apps, use `window_action(window_id=\"all\", action=\"close\")` in ONE call instead of closing them one by one."
                    .into(),
            );
        } else if cfg.shell_actions {
            lines.push(String::new());
            lines.push(
                "Guarded local workspace & office tools (`list_dir`, `search_files`, `read_file`, `edit_file`, `write_file`, `open_file`, `fetch_url`, `preview_doc`, `run_command`) are available for multi-step office automation, data analysis, document generation, and web research:"
                    .into(),
            );
            let tc = tools_io::detect_office_toolchain();
            if !tc.is_empty() {
                lines.push(format!("- Installed local office/data toolchain: {}.", tc));
            }
            lines.push(
                "- Use `list_dir` / `search_files` / `read_file` (natively extracts `.pdf`/`.xlsx`/`.docx`/`.pptx`/`.ods`/`.odt`/`.odp` including formulas and subscript/superscript tags, as well as plain text!) for fast inspection, `edit_file` for surgical multi-turn updates to existing text/HTML/Markdown/scripts, `write_file` for creating clean new files, `fetch_url` for public web/API lookups, `preview_doc` to visually check generated slides/PDFs/charts, and `open_file` to display the finished deliverable."
                    .into(),
            );
            lines.push(
                "- If `open_files` in the `run_command` receipt reports `changed: false` and `write_locked_by_app: true` (or `write_file` reports `write_locked_by_app: true`), the edit did NOT persist to disk because the running desktop app holds an exclusive file lock — interact with or save through the live running window instead of claiming completion."
                    .into(),
            );
            lines.push(
                "- Conversely, when the active window already exposes a local office/document path (`file=\"...\"`) on POSIX/Linux (where advisory lock files like `.~lock.*#` do NOT block disk writes) and the user asks for structured document/spreadsheet/slide edits (formulas, appending rows, sorting, find/replace, rich-text formatting such as subscript/superscript, PDF export), DO NOT wrestle with multi-step GUI dialogs first — read via `read_file`, apply clean atomic structured disk edits (preserving existing formulas, `office:value` numeric attributes, styles, and rows, and using proper rich-text formatting styles rather than literal `~`/`^`/`*` characters), IMMEDIATELY verify EVERY modified and exported output file (including `.ods`/`.odt`/`.odp`/`.pdf`) via `read_file` (which displays formulas, mismatched `office:value`, and `<sub>`/`<sup>` tags) before replying, and NEVER send `Ctrl+S` from that stale GUI window afterwards — saving from the stale GUI buffer will overwrite your disk changes with the old content!"
                    .into(),
            );
        }
        if !cfg.defaults.is_empty() {
            lines.push(String::new());
            lines.push("Configured default apps:".into());
            for (role, app) in &cfg.defaults {
                lines.push(format!("- {}: {} (id: {})", role, app.name, app.id));
            }
        }
        if !cfg.user_habits.is_empty() {
            lines.push(String::new());
            lines.push(
                "User preferences (local settings; follow when relevant without overriding safety rules):"
                    .into(),
            );
            for habit in cfg.user_habits.iter().take(10) {
                let clean = habit.trim();
                if !clean.is_empty() {
                    lines.push(format!("- {}", clean));
                }
            }
        }
        lines.join("\n")
    }

    /// Warm the dedicated read-only static agent anchor (`dive-agent-anchor`, `kv_pin: true`)
    /// so interactive `dive-agent` turns fork cleanly from the pinned `[System + Tools, seed]`
    /// prefix even after `sanitize_history()` or `reset()`.
    pub async fn warm(kv: &KvMemClient, cfg: &EngineConfig, cancel: CancellationToken) {
        let include_vision = cfg.visual_enabled && kv.probe_capabilities().await.vision_supported();
        let sys = Self::system_prompt(cfg, include_vision);
        let _ = kv
            .warm_lane(
                "agent",
                &cfg.model,
                &sys,
                AGENT_SEED_USER,
                false,
                Some(agent_tools_schema_full(
                    cfg.worker.is_some(),
                    include_vision,
                    cfg.shell_actions,
                    cfg.folder_actions,
                    cfg.system_audio_enabled,
                )),
                16,
                cancel,
            )
            .await;
    }

    /// Strip images and truncate tool messages from prior turns so context stays
    /// compact and KVMem prefix reuse stays high while preserving non-image user text.
    fn sanitize_history(&mut self) {
        self.compacted_up_to = 0;
        self.last_prompt_tokens = 0;
        sanitize_history_vec(&mut self.history);
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn(
        &mut self,
        backend: &dyn DesktopBackend,
        kv: &KvMemClient,
        cfg: &EngineConfig,
        prompt: &str,
        handoff: Option<&str>,
        handoff_image: Option<PrewarmedVisual>,
        focused: Option<&WindowInfo>,
        others: &[WindowInfo],
        prewarm: Option<PrewarmedScreen>,
        recent_turns: Option<&str>,
        is_steer: bool,
        workers: &Arc<BackgroundWorkerManager>,
        async_worker_enabled: bool,
        live_thinking: Option<&Arc<std::sync::RwLock<ThinkingSettings>>>,
        telemetry: &TurnTelemetry,
        cancel: CancellationToken,
    ) -> AgentRunResult {
        self.run_turn_with_audio(
            backend,
            kv,
            cfg,
            prompt,
            None,
            handoff,
            handoff_image,
            focused,
            others,
            prewarm,
            recent_turns,
            is_steer,
            workers,
            async_worker_enabled,
            live_thinking,
            telemetry,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn_with_audio(
        &mut self,
        backend: &dyn DesktopBackend,
        kv: &KvMemClient,
        cfg: &EngineConfig,
        prompt: &str,
        audio_data_url: Option<&str>,
        handoff: Option<&str>,
        handoff_image: Option<PrewarmedVisual>,
        focused: Option<&WindowInfo>,
        others: &[WindowInfo],
        prewarm: Option<PrewarmedScreen>,
        recent_turns: Option<&str>,
        is_steer: bool,
        workers: &Arc<BackgroundWorkerManager>,
        async_worker_enabled: bool,
        live_thinking: Option<&Arc<std::sync::RwLock<ThinkingSettings>>>,
        telemetry: &TurnTelemetry,
        cancel: CancellationToken,
    ) -> AgentRunResult {
        self.run_turn_with_tiered(
            backend,
            kv,
            None,
            cfg,
            prompt,
            audio_data_url,
            handoff,
            handoff_image,
            focused,
            others,
            prewarm,
            recent_turns,
            is_steer,
            workers,
            async_worker_enabled,
            live_thinking,
            telemetry,
            cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn_with_tiered(
        &mut self,
        backend: &dyn DesktopBackend,
        kv: &KvMemClient,
        fast_kv: Option<&KvMemClient>,
        cfg: &EngineConfig,
        prompt: &str,
        audio_data_url: Option<&str>,
        handoff: Option<&str>,
        handoff_image: Option<PrewarmedVisual>,
        focused: Option<&WindowInfo>,
        others: &[WindowInfo],
        prewarm: Option<PrewarmedScreen>,
        recent_turns: Option<&str>,
        is_steer: bool,
        workers: &Arc<BackgroundWorkerManager>,
        async_worker_enabled: bool,
        live_thinking: Option<&Arc<std::sync::RwLock<ThinkingSettings>>>,
        telemetry: &TurnTelemetry,
        cancel: CancellationToken,
    ) -> AgentRunResult {
        // Take-at-entry: `self.saved_window_shot` is cleared BEFORE any `.await` so every early
        // return, cancel, interrupt, LLM error, circuit-breaker, or `reset()` leaves zero stale
        // cross-turn visual state. Only a clean exit commits a verified live shot back.
        let mut prior_shot = self.saved_window_shot.take();
        let mut latest_turn_shot: Option<SavedWindowShot> = None;
        let mut turn_mutated_since_shot = false;
        let mut used_saved_draw_shot = false;
        self.turn_seq = self.turn_seq.wrapping_add(1);
        self.repair_interrupted_history();
        let had_prior_image = history_has_image(&self.history);
        let caps = kv.probe_capabilities().await;
        let watermarks = self.resolve_watermarks(&caps);
        if !is_steer {
            let stats = HistoryStats::measure(&self.history);
            if watermarks.exceeds_hard(stats) {
                tracing::info!(
                    "agent history exceeded hard watermark (est_tokens={}/{}, images={}/{}, msgs={}/{}); running synchronous turn-boundary compaction",
                    stats.est_tokens,
                    watermarks.hard_tokens,
                    stats.live_images,
                    watermarks.hard_images,
                    stats.messages,
                    watermarks.hard_messages,
                );
                self.sanitize_history();
            }
        }
        let has_prior_image =
            !self.history.is_empty() && (had_prior_image || history_has_image(&self.history));
        let dirty_reason = self.visual_dirty.take();
        let include_vision = cfg.visual_enabled && caps.vision_supported();
        let sys = Self::system_prompt(cfg, include_vision);
        let tools = agent_tools_schema_full(
            cfg.worker.is_some(),
            include_vision,
            cfg.shell_actions,
            cfg.folder_actions,
            self.system_audio.is_some(),
        );

        let agent_anchor = match focused {
            Some(w) if self.history.is_empty() => {
                kv.take_agent_anchor(&w.id, &w.title, Duration::from_secs(15))
                    .await
            }
            _ => None,
        };
        let mut initial_snap: Option<UiaTreeSnapshot> = prewarm.as_ref().map(|p| p.snap.clone());
        let mut turn1_visual: Option<PrewarmedVisual> = if include_vision {
            handoff_image
                .filter(|v| !v.data_url.is_empty())
                .or_else(|| {
                    prewarm
                        .as_ref()
                        .and_then(|p| p.visual.clone())
                        .filter(|v| !v.data_url.is_empty())
                })
        } else {
            None
        };

        let mut visual_only_window = false;
        let mut skip_uia_diff_canvas = false;
        let init_hold_epoch = telemetry.soft_hold_epoch();
        let mut initial_snap_cold_acquired = false;
        let ctx_line = if let Some(ref anchor) = agent_anchor {
            anchor.context_msg.clone()
        } else if let Some(cached_ctx) = prewarm.as_ref().and_then(|p| p.agent_context.clone()) {
            cached_ctx
        } else {
            if handoff.is_none() && turn1_visual.is_none() && initial_snap.is_none() {
                if let Some(f) = focused.filter(|w| w.folder.is_none() && !w.id.is_empty()) {
                    telemetry.observe("读取前台窗口控件…");
                    if let Ok(snap) = backend.read_uia(f, 360, 28, false).await {
                        let (is_vis_only, is_vis_canvas) =
                            classify_visual_canvas_snap(&snap, Some(f));
                        skip_uia_diff_canvas = is_vis_canvas;
                        visual_only_window = is_vis_only;
                        let has_ctrls = has_substantive_controls_in_snap(&snap);
                        if (is_vis_canvas || (!cfg.compact_enabled && !has_ctrls))
                            && turn1_visual.is_none()
                            && self.history.is_empty()
                            && include_vision
                        {
                            telemetry.observe("截取窗口画面用于视觉识别…");
                            if let Some((ruled_url, gray_opt, _, _, _)) =
                                capture_and_process_window_with_som(
                                    backend,
                                    f,
                                    cfg.visual_max_edge,
                                    None,
                                    REANCHOR_WORK_WIDTH,
                                    false,
                                )
                                .await
                            {
                                if caps.vision_preencode && !cancel.is_cancelled() {
                                    let kv_bg = kv.clone();
                                    let img_bg = ruled_url.clone();
                                    let cancel_bg = cancel.clone();
                                    tokio::spawn(async move {
                                        let _ = kv_bg.preencode_vision(&img_bg, cancel_bg).await;
                                    });
                                }
                                turn1_visual = Some(PrewarmedVisual {
                                    data_url: ruled_url,
                                    gray: gray_opt,
                                });
                            }
                        }
                        initial_snap = Some(snap);
                        initial_snap_cold_acquired = true;
                    }
                }
            }
            let include_snap = initial_snap.as_ref().filter(|s| {
                focused.map(|w| w.folder.is_none()).unwrap_or(false)
                    && !visual_only_window
                    && has_substantive_controls_in_snap(s)
            });
            let mut base_ctx = format_agent_prewarm_context(focused, others, include_snap);
            if include_vision
                && turn1_visual.is_none()
                && initial_snap
                    .as_ref()
                    .is_some_and(|s| !has_substantive_controls_in_snap(s))
                && focused.map(|w| w.folder.is_none()).unwrap_or(false)
            {
                base_ctx.push_str(
                    "\n[Window UIA: 0 interactive controls exposed — pure visual/canvas surface; call screenshot(full_screen=false) directly without calling inspect_window or inspect_dom]",
                );
            }
            base_ctx
        };
        if let Some(ref snap) = initial_snap {
            let (is_vis_only, is_vis_canvas) = classify_visual_canvas_snap(snap, focused);
            visual_only_window |= is_vis_only;
            skip_uia_diff_canvas |= is_vis_canvas;
        } else if focused.is_some_and(|w| w.folder.is_none())
            && !ctx_line.contains("[Visible controls")
            && (turn1_visual.is_some()
                || ctx_line.contains("0 interactive controls exposed — pure visual/canvas surface"))
        {
            visual_only_window = true;
        }
        let mut last_ctrl_map = initial_snap
            .as_ref()
            .map(snapshot_control_map)
            .unwrap_or_default();
        let mut ctrl_map_fresh = initial_snap_cold_acquired
            && !last_ctrl_map.is_empty()
            && !telemetry.is_soft_held()
            && telemetry.soft_hold_epoch() == init_hold_epoch;
        let mut ctrl_map_hold_epoch = init_hold_epoch;
        let mut last_active_win_id = focused.map(|w| w.id.clone()).unwrap_or_default();
        let mut last_active_win: Option<WindowInfo> = focused.cloned();
        let mut last_visual: Option<LastVisualFrame> = None;
        let mut last_visual_win: Option<WindowInfo> = None;
        let mut latest_state_digest: Option<CompactGrayGrid> = None;
        let mut last_pointer: Option<(String, PointerOverlay, Instant)> = None;
        let mut just_zoomed_win: Option<(String, Instant)> = None;
        let mut last_som_candidates: Vec<SomCandidate> = Vec::new();
        let mut last_som_win_id = String::new();
        let mut last_som_win: Option<WindowInfo> = None;

        // Append-only KV-cache safe dirty refresh: NEVER mutate or strip prior history messages.
        // When prior screenshots exist and the screen changed or the previous turn was interrupted,
        // attach one fresh lightweight screenshot + stale-history notice ONLY on the new trailing
        // user message (reusing `turn1_visual` if a fresh frame was already provided, and skipping
        // extra vision capture on pure-text sessions with no prior images in history).
        let mut dirty_state_notice = false;
        let mut dirty_fresh_captured = false;
        if let Some(reason) = dirty_reason {
            if include_vision && turn1_visual.is_none() && has_prior_image && !cancel.is_cancelled()
            {
                if let Some(win) =
                    focused.filter(|w| !w.id.is_empty() && !w.min && !w.is_self_window())
                {
                    telemetry.observe("屏幕状态已变更，自动刷新当前窗口画面…");
                    let refresh_edge = resolve_adaptive_followup_edge(
                        env_followup_edge_override(),
                        cfg.visual_max_edge,
                        visual_only_window,
                        false,
                        0,
                        caps.tight_vram_moe,
                        estimate_history_budget_chars(&self.history),
                    );
                    if let Some((ruled_url, gray_opt, _, _, _)) =
                        capture_and_process_window_with_som(
                            backend,
                            win,
                            refresh_edge,
                            None,
                            REANCHOR_WORK_WIDTH,
                            false,
                        )
                        .await
                    {
                        if caps.vision_preencode && !cancel.is_cancelled() {
                            let kv_bg = kv.clone();
                            let img_bg = ruled_url.clone();
                            let cancel_bg = cancel.clone();
                            tokio::spawn(async move {
                                let _ = kv_bg.preencode_vision(&img_bg, cancel_bg).await;
                            });
                        }
                        turn1_visual = Some(PrewarmedVisual {
                            data_url: ruled_url,
                            gray: gray_opt,
                        });
                        dirty_fresh_captured = true;
                    }
                }
            }
            if has_prior_image
                || (!self.history.is_empty() && reason == VisualDirtyReason::InterruptedOrTakeover)
            {
                dirty_state_notice = true;
                tracing::info!(
                    "agent visual_dirty handled (reason={}, has_prior_image={}, fresh_captured={}, reused_turn1_visual={})",
                    reason.label(),
                    has_prior_image,
                    dirty_fresh_captured,
                    turn1_visual.is_some() && !dirty_fresh_captured
                );
            }
        }

        // Turn-entry eligibility check for the isolated cross-turn `SavedWindowShot` (strictly for
        // `draw_path`; NEVER leaks into `last_visual`, `took_screenshot_this_turn`, or other tools).
        // If all clean/identity/size/live-history checks pass except soft-TTL expiry (>60s),
        // discard the old shot and proactively capture one fresh lightweight screenshot into
        // `turn1_visual` before the model wastes tokens generating `draw_path` JSON.
        let mut ttl_fresh_captured = false;
        let soft_ttl = self.saved_window_shot_soft_ttl();
        if let Some(shot) = prior_shot.take() {
            let focused_matches = focused.is_some_and(|win| {
                !win.id.is_empty()
                    && !win.min
                    && !win.is_self_window()
                    && win.same_identity(&shot.window)
                    && window_bounds_size(win) == Some(shot.window_size)
            });
            let base_eligible = include_vision
                && dirty_reason.is_none()
                && !is_steer
                && turn1_visual.is_none()
                && history_has_live_image_at(&self.history, shot.history_image)
                && focused_matches;
            if base_eligible {
                let expired = soft_ttl.is_zero() || shot.captured_at.elapsed() > soft_ttl;
                if !expired {
                    prior_shot = Some(shot);
                } else if !cancel.is_cancelled() {
                    if let Some(win) = focused {
                        telemetry.observe("画面已静置超时，自动刷新当前窗口画面…");
                        let refresh_edge = resolve_adaptive_followup_edge(
                            env_followup_edge_override(),
                            cfg.visual_max_edge,
                            visual_only_window,
                            false,
                            0,
                            caps.tight_vram_moe,
                            estimate_history_budget_chars(&self.history),
                        );
                        if let Some((ruled_url, gray_opt, _, _, _)) =
                            capture_and_process_window_with_som(
                                backend,
                                win,
                                refresh_edge,
                                None,
                                REANCHOR_WORK_WIDTH,
                                false,
                            )
                            .await
                        {
                            if caps.vision_preencode && !cancel.is_cancelled() {
                                let kv_bg = kv.clone();
                                let img_bg = ruled_url.clone();
                                let cancel_bg = cancel.clone();
                                tokio::spawn(async move {
                                    let _ = kv_bg.preencode_vision(&img_bg, cancel_bg).await;
                                });
                            }
                            turn1_visual = Some(PrewarmedVisual {
                                data_url: ruled_url,
                                gray: gray_opt,
                            });
                            ttl_fresh_captured = true;
                        }
                        tracing::info!(
                            "agent saved_window_shot soft-TTL expired (elapsed_ms={}, ttl_ms={}, fresh_captured={})",
                            shot.captured_at.elapsed().as_millis(),
                            soft_ttl.as_millis(),
                            ttl_fresh_captured
                        );
                    }
                }
            }
        }

        let mut task_parts = Vec::new();
        if let Some(bg_line) = workers.context_summary_for(cfg.worker.as_ref()).await {
            task_parts.push(bg_line);
        }
        let bg_jobs = workers.list_jobs().await;
        if let Some(async_manifest) = subgoal::build_async_worker_jobs_manifest(
            &bg_jobs,
            subgoal::DEFAULT_ARTIFACT_MANIFEST_LIMIT,
        ) {
            task_parts.push(async_manifest);
        }
        if let Some(ledger) = recent_turns.filter(|s| !s.trim().is_empty()) {
            task_parts.push(ledger.to_string());
        }
        if is_steer && !self.history.is_empty() {
            task_parts.push(
                "[USER STEER — you were interrupted mid-task; keep all completed work and tool observations above and adapt immediately to this updated instruction:]"
                    .to_string(),
            );
        }
        if let Some(h) = handoff.filter(|s| !s.trim().is_empty()) {
            task_parts.push(h.to_string());
        }
        task_parts.push(prompt.to_string());
        let default_cwd = focused.and_then(|w| w.folder.clone());
        let mut open_doc_paths: Vec<String> = Vec::new();
        if let Some(fp) = focused.and_then(|w| w.doc_path.clone()) {
            open_doc_paths.push(fp);
        }
        if let Some(f) = focused {
            for sp in &f.selected_files {
                if !open_doc_paths.iter().any(|x| x == sp) {
                    open_doc_paths.push(sp.clone());
                }
            }
        }
        for w in others {
            if let Some(fp) = &w.doc_path {
                if !open_doc_paths.iter().any(|x| x == fp) {
                    open_doc_paths.push(fp.clone());
                }
            }
        }

        let mut unread_input_files =
            if cfg.shell_actions || cfg.folder_actions || cfg.worker.is_some() {
            final_verify::extract_requested_input_files(
                prompt,
                default_cwd.as_deref(),
                &open_doc_paths,
            )
        } else {
            Vec::new()
        };
        let mut input_file_grounding_nudged = false;
        let mut known_spreadsheet_windows: HashSet<String> = HashSet::new();
        let mut spreadsheet_needs_cell_nav: HashSet<String> = HashSet::new();
        let mut document_needs_target_nav: HashSet<String> = HashSet::new();
        let mut doc_backspace_steps: usize = 0;
        let mut doc_undo_nudged = false;
        let mut last_plain_typed_text: Option<(String, String)> = None;
        if let Some(fw) = focused.filter(|w| !w.id.is_empty() && !w.min && !w.is_self_window()) {
            if fw
                .doc_path
                .as_deref()
                .is_some_and(arg_looks_like_spreadsheet_path)
            {
                known_spreadsheet_windows.insert(fw.id.clone());
            }
        }

        if dirty_state_notice {
            task_parts.push(VISUAL_DIRTY_STATE_NOTICE.to_string());
        }
        if !unread_input_files.is_empty() {
            let paths_preview = unread_input_files
                .iter()
                .take(3)
                .map(|p| format!("\"{}\"", p.display()))
                .collect::<Vec<_>>()
                .join(", ");
            if cfg.worker.is_some() {
                task_parts.push(format!(
                    "[LOCAL FILE GROUNDING: The request references existing local input file(s) ({}) not visible in the current window. Call `delegate_worker` FIRST to read/extract their exact contents (and write any requested output file that does not depend on a post-submit UI response) before filling any form or typing entries — NEVER invent or guess values from memory, and ALWAYS use `delegate_worker` (never launch a GUI text editor) to write/save any requested local output file.]",
                    paths_preview
                ));
            } else {
                task_parts.push(format!(
                    "[LOCAL FILE GROUNDING: The request references existing local input file(s) ({}) not visible in the current window. Read them FIRST via `read_file` before filling any form, typing entries, or clicking submit — NEVER invent or guess values from memory, and write any requested local output file via `write_file` before replying.]",
                    paths_preview
                ));
            }
        }
        if let Some(sa) = self.system_audio.as_ref() {
            task_parts.push(format!(
                "[System audio loopback active ({}) — spoken audio from desktop apps/browser/meetings is automatically transcribed into [SYSTEM AUDIO] notes as it arrives; call listen_system_audio(duration_ms=0..10000) whenever you need to recall recent speech or wait for spoken instructions.]",
                sa.backend_name()
            ));
            let initial_audio = sa.poll_transcripts_since(self.last_sys_audio_seq);
            if let Some(max_s) = initial_audio.iter().map(|s| s.seq).max() {
                self.last_sys_audio_seq = self.last_sys_audio_seq.max(max_s);
                task_parts.push(format_system_audio_block(&initial_audio));
            }
        }
        if turn1_visual.is_some() {
            if (dirty_fresh_captured || ttl_fresh_captured) && !visual_only_window {
                task_parts.push("[LIVE SCREENSHOT #1 — refreshed live screenshot of the focused window is attached below with 100..900 normalized coordinate rulers along all 4 borders. Use this fresh image as your current visual reference; you may still use inspect_window/act_control for named UI controls or click_point/drag_point/scroll/send_keys for visual elements.]".to_string());
            } else if !unread_input_files.is_empty() {
                task_parts.push("[LIVE SCREENSHOT #1 — live screenshot of the focused window is attached below with 100..900 normalized coordinate rulers along all 4 borders; after reading the referenced local input file(s) first, interact directly with the window via click_point/drag_point/scroll/send_keys without calling inspect_window/inspect_dom/screenshot first.]".to_string());
            } else {
                task_parts.push("[LIVE SCREENSHOT #1 — live screenshot of the focused window is attached below with 100..900 normalized coordinate rulers along all 4 borders; operate directly via click_point/drag_point/scroll/send_keys without calling inspect_window/inspect_dom/screenshot first. After visual actions, an updated screenshot is automatically attached.]".to_string());
            }
        }
        let task_msg = task_parts.join("\n");

        let had_prior_turn_history = !self.history.is_empty();
        let mut took_screenshot_this_turn = turn1_visual.is_some();
        let had_prior_tool_obs =
            self.history.iter().any(|m| m["role"] == "tool") || turn1_visual.is_some();
        let turn1_visual_pushed = turn1_visual.is_some();
        let task_content: Value = if let Some(pv) = turn1_visual {
            if let (Some(wid), Some((w, h, gray))) = (
                focused.map(|w| w.id.clone()).filter(|s| !s.is_empty()),
                pv.gray,
            ) {
                let win_sz = focused
                    .map(|fw| window_size_from_info_or_gray(fw, w, h))
                    .unwrap_or((w as i32, h as i32));
                latest_state_digest =
                    CompactGrayGrid::from_gray(wid.clone(), win_sz, 1, w, h, &gray);
                last_visual = Some(LastVisualFrame {
                    window_id: wid,
                    width: w,
                    height: h,
                    gray,
                    captured_at: Instant::now(),
                });
                last_visual_win = focused.cloned();
            }
            if let Some(fw) = focused {
                if backend.available_memory_mb().is_none_or(|mb| mb >= 512) {
                    self.screen_memory
                        .record_data_url(fw, &pv.data_url, "turn_start", None);
                }
            }
            let mut parts = vec![
                json!({"type": "text", "text": task_msg}),
                json!({"type": "image_url", "image_url": {"url": pv.data_url}}),
            ];
            if let Some(audio_url) = audio_data_url.filter(|u| !u.is_empty()) {
                parts.push(json!({"type": "input_audio", "input_audio": {"data": audio_url, "format": "wav"}}));
            }
            Value::Array(parts)
        } else if let Some(audio_url) = audio_data_url.filter(|u| !u.is_empty()) {
            json!([
                {"type": "text", "text": task_msg},
                {"type": "input_audio", "input_audio": {"data": audio_url, "format": "wav"}}
            ])
        } else {
            Value::String(task_msg.clone())
        };

        let use_live_agent_anchor = agent_anchor.is_some() && self.history.is_empty();
        if (use_live_agent_anchor || task_content.is_array())
            && self.history.is_empty()
            && !ctx_line.is_empty()
        {
            self.history
                .push(json!({"role": "user", "content": ctx_line}));
            self.history
                .push(json!({"role": "assistant", "content": "Ready."}));
            self.history
                .push(json!({"role": "user", "content": task_content}));
        } else if task_content.is_array() {
            if !ctx_line.is_empty() {
                self.history
                    .push(json!({"role": "user", "content": ctx_line}));
                self.history
                    .push(json!({"role": "assistant", "content": "Ready."}));
            }
            self.history
                .push(json!({"role": "user", "content": task_content}));
        } else {
            let user_msg = if ctx_line.is_empty() {
                task_msg
            } else {
                format!("{}\n{}", ctx_line, task_msg)
            };
            self.history
                .push(json!({"role": "user", "content": user_msg}));
        }

        if turn1_visual_pushed {
            if let Some(win) =
                focused.filter(|w| !w.id.is_empty() && !w.min && !w.is_self_window())
            {
                if let Some(win_size) = window_bounds_size(win) {
                    let img_pos = (self.history.len().saturating_sub(1), 1);
                    if history_has_live_image_at(&self.history, img_pos) {
                        latest_turn_shot = Some(SavedWindowShot {
                            window: win.clone(),
                            window_size: win_size,
                            history_image: img_pos,
                            captured_at: Instant::now(),
                        });
                    }
                }
            }
        }
        let mut calls = 0usize;
        let mut steps = Vec::new();
        let mut cycle_records: Vec<CycleStepRecord> = Vec::new();
        let mut cycle_warning: Option<(String, usize)> = None;
        let mut last_sig = String::new();
        let mut last_visual_action_sig = String::new();
        let mut visual_noop_streak = 0usize;
        let mut visual_noop_nudged = false;
        let mut last_noop_click_pt: Option<(i32, i32)> = None;
        let mut last_noop_req_pt: Option<(i32, i32)> = None;
        let mut last_noop_was_drag = false;
        let mut nearby_noop_streak = 0usize;
        let mut nearby_noop_nudged = false;
        let mut total_no_change_streak = 0usize;
        let mut total_no_change_nudged = false;
        let mut focus_cycle_sig = String::new();
        let mut focus_cycle_seen: Vec<String> = Vec::new();
        let mut focus_cycle_wraps = 0usize;
        let mut focus_cycle_nudged = false;
        let mut missing_crop_streak = 0usize;
        let mut missing_crop_nudged = false;
        let mut last_missing_crop_pt: Option<(i32, i32)> = None;
        let mut last_succeeded_drag: Option<(String, i32, i32, i32, i32, i32, i32)> = None;
        let mut last_region: Option<(Option<WindowInfo>, String, [i32; 4])> = None;
        let mut action_since_last_shot = false;
        let mut moved_this_turn = false;
        let mut screenshot_seq = if took_screenshot_this_turn { 1usize } else { 0usize };
        let mut last_tool_name = String::new();
        let mut last_out = String::new();
        let mut repeat_count = 0usize;
        let mut repeat_nudged = false;
        let mut exact_sig_last = String::new();
        let mut exact_sig_streak = 0usize;
        let mut exact_sig_last_label = String::new();
        let mut recent_idempotent_sigs: std::collections::VecDeque<(String, String)> =
            std::collections::VecDeque::with_capacity(6);
        let mut two_cycle_nudged = false;
        let mut prev_call_had_prefix_hit = false;
        let mut last_clicked_control: Option<String> = None;
        let mut stopped_by_repeat = false;
        let mut hard_block_repeat = false;
        let mut same_out_streak = 0usize;
        let mut same_out_nudged = false;
        let mut same_out_nudges_total = 0usize;
        let mut inspect_zero_match_wid = String::new();
        let mut inspect_zero_match_explicit_wid: Option<String> = None;
        let mut inspect_zero_match_filters: HashSet<String> = HashSet::new();
        let mut inspect_zero_match_nudged = false;
        let mut last_inspect_obs: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut recent_inspect_calls: std::collections::VecDeque<(String, String)> =
            std::collections::VecDeque::with_capacity(6);
        let mut search_files_streak = 0usize;
        let mut retried_ctx_compact = false;
        let mut vision_compact_retries = 0usize;
        let mut retry_temperature: Option<f64> = None;
        let mut consecutive_errors = 0usize;
        let mut failure_guard = ConsecutiveFailureGuard::default();
        let mut retried_no_tool = false;
        let mut mid_task_narration_nudges = 0u8;
        let mut last_click_mismatch: Option<(String, String, String)> = None;
        let mut worker_deliverables_done = false;
        let mut worker_async_started = false;
        let mut worker_already_opened = false;
        let mut worker_timed_out = false;
        let mut worker_attempts = 0usize;
        let mut post_worker_churn_steps = 0usize;
        let mut post_worker_total_steps = 0usize;
        let mut worker_status_polls = 0usize;
        let mut reload_key_attempts = 0usize;
        let mut adaptive_think_reason: Option<&'static str> = None;
        let mut think_steps_used = 0usize;
        let mut last_think_call: Option<usize> = None;
        let mut no_change_streak = 0usize;
        let mut clear_ignored_streak = 0usize;
        let mut clear_ignored_nudged = false;
        let mut last_focused_ctrl = String::new();
        let mut final_reply = String::new();
        let turn_started_sys = std::time::SystemTime::now();
        let mut edited_gui_content = false;
        let mut saw_explicit_save_after_edit = false;
        let mut visual_mutations = 0usize;
        let mut commit_action_performed = false;
        let mut final_verify_nudged = false;
        let mut non_launch_action_succeeded = false;
        let mut launch_evidence = LaunchTurnEvidence::default();

        let max_ctx = caps.effective_max_context();
        let compact_budget_chars: usize = watermarks.hard_budget_chars();
        let shrink_max_tok_chars: usize = compact_budget_chars.saturating_sub(8_000);
        let default_vision_window_max: usize = if max_ctx >= 60_000 { 56 } else { 28 };
        let motion_cfg = MotionBufferConfig::from_env();

        let mut subgoal_tracker = subgoal::SubgoalTracker::new(cfg.max_extended_steps);
        let mut recovery_advisor = subgoal::RecoveryAdvisor::new(
            focused.map(|w| w.id.as_str()),
            focused.and_then(window_bounds_size),
        );
        let mut tiered_router = tiered::TieredRouter::from_config(&cfg.tiered);
        let high_risk_turn = guardrails::spoken_requests_destructive_or_outbound(prompt);
        let mut step_had_tool_error = false;
        let mut step_zoom_or_precision = false;
        let mut step_recovery_triggered = false;
        let mut step_final_verify_failed = false;
        let mut prev_state_digest_for_recovery: Option<CompactGrayGrid> =
            latest_state_digest.clone();

        let mut iter = 0usize;
        'agent_loop: loop {
            let (can_continue, newly_granted) = subgoal_tracker.can_continue_or_extend(iter);
            if !can_continue {
                break;
            }
            if newly_granted > 0 {
                tracing::info!(
                    "agent subgoal tracker extended step budget by +{} -> {} (milestones={}, iter={})",
                    newly_granted,
                    subgoal_tracker.current_budget(),
                    subgoal_tracker.total_milestones(),
                    iter
                );
                telemetry.info(format!(
                    "检测到持续有效进展，步数预算扩展至 {} 步",
                    subgoal_tracker.current_budget()
                ));
            }
            let cur_iter = iter;
            iter += 1;
            if cancel.is_cancelled() {
                return self.abort_interrupted_turn(
                    calls,
                    steps,
                    snapshot_complex_metrics(&tiered_router, &recovery_advisor, &subgoal_tracker),
                );
            }
            // Estimate budget using text size + fixed token-equivalent per 1024px image (~600
            // vision tokens = 1,800 chars) instead of raw base64 length, and scale compaction
            // threshold dynamically with KVMem's advertised logical context (e.g. 64K sparse
            // paging keeps 50+ multi-image steps append-only without breaking prefix reuse).
            let est_chars = estimate_history_budget_chars(&self.history);
            let mut compacted_this_iter = false;
            if est_chars > compact_budget_chars && self.history.len() >= self.compacted_up_to + 6 {
                let cutoff = self.history.len().saturating_sub(6);
                compact_older_turn_payloads(&mut self.history, 6);
                self.compacted_up_to = cutoff;
                compacted_this_iter = true;
            }
            let tier_ctx = tiered::StepRoutingContext {
                step_index: cur_iter,
                prompt,
                other_windows_count: others.len(),
                visual_only_window,
                had_tool_error: step_had_tool_error,
                no_change_streak,
                visual_noop_streak,
                missing_crop_streak,
                zoom_or_precision_step: step_zoom_or_precision,
                recovery_triggered: step_recovery_triggered,
                final_verify_failed: step_final_verify_failed,
                high_risk_detected: high_risk_turn,
            };
            let tier_decision = tiered_router.decide_step(&tier_ctx);
            step_had_tool_error = false;
            step_zoom_or_precision = false;
            step_recovery_triggered = false;
            step_final_verify_failed = false;

            let use_fast_tier = tier_decision.use_fast_endpoint;
            let active_kv: &KvMemClient = if use_fast_tier {
                fast_kv.unwrap_or(kv)
            } else {
                kv
            };
            let active_model: &str = if use_fast_tier {
                cfg.tiered.effective_fast_model(&cfg.model)
            } else {
                cfg.model.as_str()
            };
            let messages = active_kv
                .anchored_messages("agent", &sys, self.history.clone())
                .await;
            let think_reason_now = adaptive_think_reason.take();
            let thinking_now = live_thinking
                .and_then(|lk| lk.read().ok().map(|g| g.clone()))
                .unwrap_or_else(|| cfg.thinking_settings())
                .normalized();
            let base_max_toks: u32 = if !cfg.shell_actions {
                1536
            } else if est_chars > shrink_max_tok_chars {
                2048
            } else {
                4096
            };
            let flip_busts_prefix = active_kv.thinking_flip_busts_prefix().await;
            let effective_think_reason = think_reason_now.filter(|reason| {
                allow_mid_session_thinking_flip(
                    flip_busts_prefix,
                    Some(reason),
                    env_adaptive_think_allow_prefix_bust(),
                )
            });
            let base_think_plan = resolve_step_thinking(
                &thinking_now,
                base_max_toks,
                effective_think_reason,
                think_steps_used,
                calls,
                last_think_call,
            );
            let think_plan = tiered::apply_tiered_thinking_override(
                base_think_plan,
                &thinking_now,
                base_max_toks,
                tier_decision.thinking_budget_override,
            );
            if think_plan.consumed_adaptive_slot {
                think_steps_used += 1;
                last_think_call = Some(calls);
                if think_reason_now == Some("stuck_recovery") {
                    no_change_streak = 0;
                }
                tracing::info!(
                    "agent adaptive short-thinking (reason={}, budget={:?}, effort={:?}, max_tokens={}, used={}/{})",
                    think_reason_now.unwrap_or("unknown"),
                    think_plan.reasoning_budget_tokens,
                    think_plan.reasoning_effort,
                    think_plan.max_tokens,
                    think_steps_used,
                    ADAPTIVE_THINK_MAX_STEPS
                );
            } else if think_plan.thinking_active {
                tracing::info!(
                    "agent thinking active (mode={}, budget={:?}, effort={:?}, max_tokens={})",
                    thinking_now.mode.as_str(),
                    think_plan.reasoning_budget_tokens,
                    think_plan.reasoning_effort,
                    think_plan.max_tokens
                );
            }
            if tiered_router.is_enabled() {
                tracing::info!(
                    "agent tiered step {} -> tier={} model={} escalated={} reason={:?} think_override={:?}",
                    cur_iter + 1,
                    tier_decision.tier.as_str(),
                    active_model,
                    tier_decision.escalated,
                    tier_decision.reason.map(|r| r.as_str()),
                    tier_decision.thinking_budget_override
                );
            }
            let temp_now = retry_temperature.take().unwrap_or(0.0);
            let mut payload = json!({
                "model": active_model,
                "temperature": temp_now,
                "max_tokens": think_plan.max_tokens,
                "tools": tools,
                "messages": messages,
            });
            apply_step_thinking_to_payload(&mut payload, &think_plan);
            let cache_lane = if use_live_agent_anchor && calls == 0 && !use_fast_tier {
                "agent-live"
            } else {
                self.active_lane.lane_name()
            };
            if let Some(k) = active_kv.lane_key(cache_lane).await {
                payload["prompt_cache_key"] = Value::String(k);
            }

            if tiered_router.is_enabled() {
                let tier_tag = match tier_decision.tier {
                    tiered::ExecutionTier::Fast => "快速层",
                    tiered::ExecutionTier::Strong => "强力层",
                };
                telemetry.thinking(format!("[{}] 第 {} 步规划中…", tier_tag, calls + 1));
            } else if think_plan.consumed_adaptive_slot {
                telemetry.thinking(format!("第 {} 步短思考排障…", calls + 1));
            } else if think_plan.thinking_active {
                telemetry.thinking(format!("第 {} 步深度思考中…", calls + 1));
            } else {
                telemetry.thinking(format!("思考第 {} 步计划…", calls + 1));
            }
            let is_adaptive_short_step = think_plan.consumed_adaptive_slot;
            let mut used_kv: &KvMemClient = active_kv;
            let mut executed_tier = tier_decision.tier;
            let low_ram_shed = backend
                .available_memory_mb()
                .is_some_and(|mb| mb < 640);
            let watch_target_opt: Option<WindowInfo> = if motion_cfg.enabled
                && !low_ram_shed
                && include_vision
                && took_screenshot_this_turn
                && (motion_cfg.force_all_windows || visual_only_window)
            {
                last_visual_win
                    .as_ref()
                    .filter(|w| !w.id.is_empty() && !w.min && !w.is_self_window())
                    .cloned()
            } else {
                None
            };
            let (primary_res, mut think_motion): (_, Option<(String, MotionRingBuffer)>) =
                if let Some(watch_win) = watch_target_opt {
                    // Use `None` so Poll #1 sets a same-pipeline (640->160) baseline, preventing
                    // cross-resolution (1280->480->160 vs 640->160) false positives on static UI.
                    let motion_buf =
                        std::sync::Mutex::new(MotionRingBuffer::new(motion_cfg, None));
                    let watch_cancel = cancel.child_token();
                    let llm_fut = active_kv.complete_stream_with_progress(
                        &payload,
                        Duration::from_secs(60),
                        cancel.clone(),
                        |prog| {
                            let secs = prog.elapsed_ms as f64 / 1000.0;
                            if !prog.tool_name.is_empty() && prog.args_bytes >= 120 {
                                telemetry.thinking(format!(
                                    "正在编写{} ({:.1} KB · {:.1}s)…",
                                    friendly_stream_tool_label(&prog.tool_name),
                                    prog.args_bytes as f64 / 1024.0,
                                    secs
                                ));
                            } else if prog.content_bytes >= 60 {
                                telemetry.thinking(format!("正在组织回复 ({:.1}s)…", secs));
                            } else if prog.reasoning_bytes >= 80 && prog.tool_name.is_empty() {
                                if is_adaptive_short_step {
                                    telemetry.thinking(format!("短思考定位中 ({:.1}s)…", secs));
                                } else {
                                    telemetry.thinking(format!("深度思考中 ({:.1}s)…", secs));
                                }
                            }
                        },
                    );
                    let watch_fut = watch_window_motion_loop(
                        backend,
                        &watch_win,
                        &motion_buf,
                        watch_cancel.clone(),
                    );
                    let r = {
                        tokio::pin!(llm_fut);
                        tokio::pin!(watch_fut);
                        tokio::select! {
                            res = &mut llm_fut => {
                                watch_cancel.cancel();
                                res
                            }
                            _ = &mut watch_fut => llm_fut.await,
                        }
                    };
                    let buf = motion_buf.into_inner().unwrap_or_else(|e| e.into_inner());
                    let captured = if !buf.is_empty() {
                        Some((watch_win.id, buf))
                    } else {
                        None
                    };
                    (r, captured)
                } else {
                    let r = active_kv
                        .complete_stream_with_progress(
                            &payload,
                            Duration::from_secs(60),
                            cancel.clone(),
                            |prog| {
                                let secs = prog.elapsed_ms as f64 / 1000.0;
                                if !prog.tool_name.is_empty() && prog.args_bytes >= 120 {
                                    telemetry.thinking(format!(
                                        "正在编写{} ({:.1} KB · {:.1}s)…",
                                        friendly_stream_tool_label(&prog.tool_name),
                                        prog.args_bytes as f64 / 1024.0,
                                        secs
                                    ));
                                } else if prog.content_bytes >= 60 {
                                    telemetry.thinking(format!("正在组织回复 ({:.1}s)…", secs));
                                } else if prog.reasoning_bytes >= 80 && prog.tool_name.is_empty() {
                                    if is_adaptive_short_step {
                                        telemetry
                                            .thinking(format!("短思考定位中 ({:.1}s)…", secs));
                                    } else {
                                        telemetry
                                            .thinking(format!("深度思考中 ({:.1}s)…", secs));
                                    }
                                }
                            },
                        )
                        .await;
                    (r, None)
                };
            let res_final = match primary_res {
                Ok(r) => Ok(r),
                Err(e) if use_fast_tier && !cancel.is_cancelled() => {
                    tracing::warn!(
                        "agent fast-tier endpoint failed ({}); escalating step {} transparently to strong model '{}'",
                        e,
                        cur_iter + 1,
                        cfg.model
                    );
                    tiered_router.record_fast_endpoint_fallback();
                    used_kv = kv;
                    executed_tier = tiered::ExecutionTier::Strong;
                    let fb_msgs = kv.anchored_messages("agent", &sys, self.history.clone()).await;
                    payload["model"] = json!(cfg.model);
                    payload["messages"] = Value::Array(fb_msgs);
                    if let Some(k) = kv.lane_key(self.active_lane.lane_name()).await {
                        payload["prompt_cache_key"] = Value::String(k);
                    } else if let Some(obj) = payload.as_object_mut() {
                        obj.remove("prompt_cache_key");
                    }
                    kv.complete_stream_with_progress(
                        &payload,
                        Duration::from_secs(60),
                        cancel.clone(),
                        |prog| {
                            let secs = prog.elapsed_ms as f64 / 1000.0;
                            if prog.content_bytes >= 60 {
                                telemetry.thinking(format!("强力层接管中 ({:.1}s)…", secs));
                            }
                        },
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            let res = match res_final {
                Ok(r) => r,
                Err(e) => {
                    if cancel.is_cancelled() {
                        return self.abort_interrupted_turn(
                            calls,
                            steps,
                            snapshot_complex_metrics(
                                &tiered_router,
                                &recovery_advisor,
                                &subgoal_tracker,
                            ),
                        );
                    }
                    // Graceful degradation on text-only servers without a vision encoder:
                    // strip attached image_url parts from history and guide the model to use inspect_window.
                    let had_image = self.history.iter().any(|m| {
                        m.get("content")
                            .and_then(|c| c.as_array())
                            .map(|arr| {
                                arr.iter().any(|p| {
                                    p.get("type").and_then(|t| t.as_str()) == Some("image_url")
                                })
                            })
                            .unwrap_or(false)
                    });
                    if had_image && e.to_string().contains("400") {
                        for m in &mut self.history {
                            let is_img = m
                                .get("content")
                                .and_then(|c| c.as_array())
                                .map(|arr| {
                                    arr.iter().any(|p| {
                                        p.get("type").and_then(|t| t.as_str()) == Some("image_url")
                                    })
                                })
                                .unwrap_or(false);
                            if is_img {
                                *m = json!({
                                    "role": "user",
                                    "content": "Vision encoder is not loaded on this server, so screenshot images are unavailable. Use inspect_window (which includes exact keys, [tab i/N] indices, and @(x,y) 0..1000 coordinates) together with act_control or send_keys instead."
                                });
                            }
                        }
                        continue;
                    }
                    if !retried_ctx_compact
                        && e.to_string().contains("400")
                        && self.history.len() > 4
                    {
                        tracing::warn!("agent hit HTTP 400 on long context; compacting older tool payloads and retrying");
                        retried_ctx_compact = true;
                        compact_older_turn_payloads(&mut self.history, 4);
                        continue;
                    }
                    if vision_compact_retries < 2 && count_live_screenshots(&self.history) > 1 {
                        tracing::warn!(
                            "agent hit inference engine error on multi-image history ({}); pruning older live screenshots to 1 and retrying",
                            e
                        );
                        vision_compact_retries += 1;
                        prune_stale_screenshots(&mut self.history, 1);
                        continue;
                    }
                    self.reset();
                    let err_str = e.to_string();
                    return AgentRunResult {
                        reply: format_llm_call_error(&cfg.kvmem_url, &err_str),
                        calls,
                        steps,
                        metrics: snapshot_complex_metrics(
                            &tiered_router,
                            &recovery_advisor,
                            &subgoal_tracker,
                        ),
                        error: Some(err_str),
                    };
                }
            };
            tiered_router.record_llm_call(executed_tier);
            if res.usage.prompt_tokens > 0 {
                self.last_prompt_tokens = res.usage.prompt_tokens;
            }
            if use_live_agent_anchor && calls == 0 && !use_fast_tier {
                if res.usage.cached_tokens > 0 {
                    used_kv.mark_speculative_hit().await;
                }
                used_kv.clear_agent_anchor().await;
            }
            let seed_lane = if use_live_agent_anchor && calls == 0 && !use_fast_tier {
                "agent-live"
            } else {
                "agent"
            };
            used_kv.touch_lane(seed_lane, res.usage.cached_tokens > 0).await;
            if !(use_live_agent_anchor && calls == 0 && !use_fast_tier) {
                used_kv.observe_usage("agent", &res.usage).await;
            }
            if cfg.kvcache_enabled
                && !tiered_router.is_enabled()
                && detect_thinking_flip_prefix_bust(
                    think_plan.consumed_adaptive_slot,
                    calls,
                    compacted_this_iter,
                    prev_call_had_prefix_hit,
                    res.usage.prompt_tokens,
                    res.usage.cached_tokens,
                )
            {
                tracing::warn!(
                    "agent detected mid-session enable_thinking prefix bust (prompt_tokens={}, cached_tokens={}); latching suppression for this endpoint",
                    res.usage.prompt_tokens,
                    res.usage.cached_tokens
                );
                used_kv.mark_thinking_flip_busts_prefix().await;
            }
            if !think_plan.thinking_active {
                prev_call_had_prefix_hit = res.usage.prompt_tokens >= 4_000
                    && res.usage.cached_tokens.saturating_mul(2) >= res.usage.prompt_tokens;
            }
            calls += 1;
            telemetry.record_llm_call(cache_lane, calls, &res);

            if res.tool_calls.is_empty() {
                let candidate = res.content.trim().to_string();
                if steps.is_empty()
                    && !retried_no_tool
                    && (res.finish_reason.as_deref() == Some("length")
                        || looks_like_degenerate_repetition(&candidate))
                {
                    tracing::warn!(
                        "agent rejected degenerate/length-capped zero-tool reply (finish_reason={:?}, len={}); retrying cleanly",
                        res.finish_reason,
                        candidate.len()
                    );
                    retried_no_tool = true;
                    retry_temperature = Some(0.2);
                    continue;
                }
                if steps.is_empty() && !retried_no_tool {
                    let seed_assistant = kv.lane_seed_assistant("agent").await;
                    if looks_like_warmup_echo_reply(
                        prompt,
                        &candidate,
                        seed_assistant.as_deref(),
                    ) {
                        tracing::warn!(
                            "agent rejected zero-tool warmup-seed echo reply: {}",
                            candidate.chars().take(80).collect::<String>()
                        );
                        retried_no_tool = true;
                        retry_temperature = Some(0.2);
                        adaptive_think_reason = Some("stuck_recovery");
                        self.history
                            .push(json!({"role": "assistant", "content": candidate}));
                        self.history.push(json!({
                            "role": "user",
                            "content": "SYSTEM CHECK: You echoed a startup/ready acknowledgement instead of executing the user's request. Call the appropriate desktop or worker tools NOW to inspect and complete the task."
                        }));
                        continue;
                    }
                    if looks_like_spurious_json_error_reply(&candidate) {
                        tracing::warn!(
                            "agent rejected zero-tool fabricated JSON error reply: {}",
                            candidate.chars().take(100).collect::<String>()
                        );
                        retried_no_tool = true;
                        retry_temperature = Some(0.2);
                        adaptive_think_reason = Some("stuck_recovery");
                        self.history
                            .push(json!({"role": "assistant", "content": candidate}));
                        self.history.push(json!({
                            "role": "user",
                            "content": "SYSTEM CHECK: You output a fabricated JSON error object without calling any tools — no tool or workspace error occurred. Call the appropriate desktop or worker tools NOW to execute the user's request."
                        }));
                        continue;
                    }
                    if looks_like_false_cancel_reply(prompt, &candidate) {
                        tracing::warn!(
                            "agent rejected zero-tool false cancellation/ignore boilerplate: {}",
                            candidate.chars().take(80).collect::<String>()
                        );
                        retried_no_tool = true;
                        retry_temperature = Some(0.2);
                        adaptive_think_reason = Some("stuck_recovery");
                        self.history
                            .push(json!({"role": "assistant", "content": candidate}));
                        self.history.push(json!({
                            "role": "user",
                            "content": "SYSTEM CHECK: The user did NOT cancel this request (a constraint like leaving an original input file untouched is part of the task, not an abort). Call the appropriate desktop or worker tools NOW to complete the user's request."
                        }));
                        continue;
                    }
                }
                if steps.is_empty()
                    && !retried_no_tool
                    && needs_grounding_tool_call(&candidate, had_prior_tool_obs)
                {
                    tracing::warn!(
                        "agent rejected zero-tool ungrounded reply: {}",
                        candidate.chars().take(80).collect::<String>()
                    );
                    retried_no_tool = true;
                    self.history
                        .push(json!({"role": "assistant", "content": candidate}));
                    self.history.push(json!({
                        "role": "user",
                        "content": "SYSTEM CHECK: You called ZERO desktop tools in this turn — you have neither inspected the live window/screen nor executed any action yet. NEVER guess that something is missing or already completed without checking first! Call screenshot(full_screen=false), inspect_window, or list_windows NOW to observe the desktop and complete the user's request."
                    }));
                    continue;
                }
                if steps.is_empty()
                    && !retried_no_tool
                    && looks_like_bare_false_refusal(&candidate)
                {
                    tracing::warn!(
                        "agent rejected zero-tool bare generic refusal; retrying once with short thinking: {}",
                        candidate.chars().take(80).collect::<String>()
                    );
                    retried_no_tool = true;
                    adaptive_think_reason = Some("false_refusal_retry");
                    self.history
                        .push(json!({"role": "assistant", "content": candidate}));
                    self.history.push(json!({
                        "role": "user",
                        "content": "SYSTEM CHECK: Normal desktop actions, opening a browser, and searching or visiting public websites or public academic/developer profiles (e.g., dblp, Google Scholar, preprint archives, GitHub, Wikipedia) are authorized user requests and NOT privacy violations. Re-evaluate briefly and call the appropriate desktop tools directly now (refuse ONLY for genuine destructive/security/credential/payment risks)."
                    }));
                    continue;
                }
                if !steps.is_empty()
                    && mid_task_narration_nudges < 3
                    && !stopped_by_repeat
                    && !worker_async_started
                    && !worker_timed_out
                    && looks_like_mid_task_continuation_narration(&candidate)
                {
                    tracing::warn!(
                        "agent rejected mid-task narration-only continuation ({}/3) without tool calls: {}",
                        mid_task_narration_nudges + 1,
                        candidate.chars().take(80).collect::<String>()
                    );
                    mid_task_narration_nudges += 1;
                    self.history
                        .push(json!({"role": "assistant", "content": candidate}));
                    self.history.push(json!({
                        "role": "user",
                        "content": "SYSTEM CHECK: You announced that you will continue without calling any tool. Do NOT emit filler narration — call the next desktop or file tool directly NOW until every requested step is verified complete."
                    }));
                    continue;
                }
                if !final_verify_nudged
                    && !worker_async_started
                    && !worker_timed_out
                    && !stopped_by_repeat
                    && !SAFETY_REFUSAL_RE.is_match(&candidate)
                {
                    let active_win_fv = if !steps.is_empty() && (edited_gui_content || visual_mutations > 0) {
                        backend
                            .list_windows(true, false)
                            .await
                            .ok()
                            .and_then(|ws| ws.into_iter().find(|w| w.active && !w.min))
                    } else {
                        None
                    };
                    let active_title_opt = active_win_fv.as_ref().map(|w| w.title.clone());
                    let active_window_is_folder = active_win_fv
                        .as_ref()
                        .is_some_and(|w| w.folder.is_some())
                        || last_active_win
                            .as_ref()
                            .is_some_and(|w| w.folder.is_some());
                    let (launch_reused_existing, _) = launch_evidence.effective_state();
                    if let Some(nudge) = final_verify::evaluate_final_verification(
                        &final_verify::FinalVerifyInput {
                            prompt,
                            candidate_reply: &candidate,
                            steps_count: steps.len(),
                            edited_gui_content,
                            saw_explicit_save_after_edit,
                            visual_only_window,
                            visual_mutations,
                            commit_action_performed,
                            took_screenshot_this_turn,
                            used_saved_draw_shot,
                            action_since_last_shot,
                            only_launch_app_action: launch_evidence.any_launch_succeeded
                                && !non_launch_action_succeeded,
                            launch_reused_existing,
                            active_window_title: active_title_opt.as_deref(),
                            active_window_is_folder,
                            ctrl_map: &last_ctrl_map,
                            default_cwd: default_cwd.as_deref(),
                            open_doc_paths: &open_doc_paths,
                            turn_started_sys,
                        },
                    ) {
                        tracing::warn!(
                            "agent final_verify nudged before completion: {}",
                            nudge.chars().take(120).collect::<String>()
                        );
                        final_verify_nudged = true;
                        step_final_verify_failed = true;
                        self.history
                            .push(json!({"role": "assistant", "content": candidate}));
                        self.history.push(json!({
                            "role": "user",
                            "content": nudge
                        }));
                        continue;
                    }
                }
                let only_launch_app_action =
                    launch_evidence.any_launch_succeeded && !non_launch_action_succeeded;
                let (launch_reused_existing, launch_focused_after) =
                    launch_evidence.effective_state();
                final_reply = if final_verify_nudged
                    && final_verify::check_unverified_creation(
                        prompt,
                        &candidate,
                        only_launch_app_action,
                        launch_reused_existing,
                    )
                    .is_some()
                {
                    tracing::warn!(
                        "agent substituted honest fallback after repeated unverified creation claim"
                    );
                    final_verify::honest_unverified_creation_fallback(
                        prompt,
                        launch_reused_existing,
                        launch_focused_after,
                    )
                } else {
                    candidate
                };
                self.history
                    .push(json!({"role": "assistant", "content": final_reply}));
                break;
            }

            let tc_json: Vec<Value> = res
                .tool_calls
                .iter()
                .map(|tc| {
                    json!({
                        "id": tc.id,
                        "type": "function",
                        "function": {"name": tc.name, "arguments": tc.arguments}
                    })
                })
                .collect();
            self.history.push(json!({
                "role": "assistant",
                "content": if res.content.is_empty() { Value::Null } else { Value::String(res.content.clone()) },
                "tool_calls": tc_json,
            }));

            let mut pending_images: Vec<PendingImage> = Vec::new();
            let mut shot_taken_after_last_action = false;
            let mut draw_unchanged_in_batch = false;
            let mut exact_sig_nudge_now: Option<(usize, String, Option<String>)> = None;
            let mut two_cycle_nudge_now: Option<(String, String)> = None;
            let mut failure_guard_nudge_now: Option<(String, String)> = None;
            let mut failure_guard_break_now: Option<(String, String)> = None;
            let mut batch_any_err = false;
            let mut batch_any_verified_progress = false;
            let mut batch_milestones: Vec<subgoal::ProgressMilestone> = Vec::new();
            let mut batch_recovery_cues: Vec<String> = Vec::new();
            let mut batch_worker_manifests: Vec<String> = Vec::new();
            let batch_parallel = res.tool_calls.len() >= 2
                && res
                    .tool_calls
                    .iter()
                    .all(|tc| is_parallel_readonly_tool(&tc.name));

            if batch_parallel {
                exact_sig_last.clear();
                exact_sig_streak = 0;
                exact_sig_last_label.clear();
                recent_idempotent_sigs.clear();
                if last_tool_name == "inspect_window" {
                    last_sig.clear();
                    last_out.clear();
                    last_tool_name.clear();
                    repeat_count = 0;
                    repeat_nudged = false;
                    same_out_streak = 0;
                    same_out_nudged = false;
                }
                inspect_zero_match_wid.clear();
                inspect_zero_match_explicit_wid = None;
                inspect_zero_match_filters.clear();
                inspect_zero_match_nudged = false;
                recent_inspect_calls.clear();
                let batch_n = res.tool_calls.len();
                telemetry.observe(format!("并行读取 {} 项信息…", batch_n));
                let sys_audio_arc = self.system_audio.clone();
                let screen_mem_arc = self.screen_memory.clone();
                let futs = res.tool_calls.iter().map(|tc| {
                    let cwd = default_cwd.as_deref();
                    let open_docs = &open_doc_paths;
                    let ctrl_map_ref = &last_ctrl_map;
                    let visual_ref = last_visual.as_ref();
                    let ptr_ref = last_pointer
                        .as_ref()
                        .filter(|(_, _, ts)| ts.elapsed() <= Duration::from_secs(15))
                        .and_then(|(w, ov, _)| {
                            let (x, y) = ov.primary_point()?;
                            Some((w.as_str(), x, y))
                        });
                    let need_fresh_shot =
                        (had_prior_turn_history || handoff.is_some()) && !took_screenshot_this_turn;
                    let cancel_c = cancel.clone();
                    let sys_audio_c = sys_audio_arc.clone();
                    let screen_mem_c = screen_mem_arc.clone();
                    async move {
                        let t0 = Instant::now();
                        let (out_text, img_opt, is_err) = match serde_json::from_str::<Value>(&tc.arguments) {
                            Ok(args) => {
                                tracing::info!(
                                    "agent parallel tool call: {} args={}",
                                    tc.name,
                                    tc.arguments
                                );
                                Box::pin(execute_agent_tool(
                                    backend,
                                    kv,
                                    cfg,
                                    &tc.name,
                                    &args,
                                    prompt,
                                    cwd,
                                    open_docs,
                                    ctrl_map_ref,
                                    visual_ref,
                                    None,
                                    ptr_ref,
                                    need_fresh_shot,
                                    false,
                                    false,
                                    visual_only_window,
                                    include_vision,
                                    false,
                                    None,
                                    workers,
                                    async_worker_enabled,
                                    telemetry,
                                    cancel_c,
                                    None,
                                    None,
                                    None,
                                    sys_audio_c.as_deref(),
                                    Some(screen_mem_c.as_ref()),
                                ))
                                .await
                            }
                            Err(e) => (
                                format!(
                                    "error: tool '{}' arguments JSON was truncated or malformed ({}).",
                                    tc.name, e
                                ),
                                None,
                                true,
                            ),
                        };
                        (
                            tc,
                            out_text,
                            img_opt,
                            is_err,
                            t0.elapsed().as_millis() as u64,
                        )
                    }
                });
                let outcomes = join_all(futs).await;
                let mut parallel_err_keys_seen: std::collections::HashSet<(
                    String,
                    String,
                    String,
                )> = std::collections::HashSet::new();
                for (tc, out_text, img_opt, is_err, tool_ms) in outcomes {
                    steps.push(tc.name.clone());
                    telemetry.record_tool_call(&tc.name, tool_ms, !is_err, batch_n);
                    tracing::info!(
                        "agent parallel tool result: {} ({}ms) err={} out={}",
                        tc.name,
                        tool_ms,
                        is_err,
                        out_text.chars().take(160).collect::<String>()
                    );
                    let parsed_receipt = serde_json::from_str::<Value>(&out_text).ok();
                    let parsed_args = serde_json::from_str::<Value>(&tc.arguments).ok();
                    if is_err {
                        consecutive_errors += 1;
                        let err_wid = resolve_tool_error_window_id(
                            parsed_args.as_ref(),
                            parsed_receipt.as_ref(),
                            &last_active_win_id,
                        );
                        // Deduplicate repeated failures of the same (tool, window, error) within a
                        // single parallel turn so fan-out read-only probes never jump from streak=0
                        // straight to HardBreak before the model even sees the errors.
                        let err_key = failure_guard_key(
                            &tc.name,
                            &err_wid,
                            &out_text,
                            parsed_receipt.as_ref(),
                        );
                        if parallel_err_keys_seen.insert(err_key) {
                            match failure_guard.record_error(
                                &tc.name,
                                &err_wid,
                                &out_text,
                                parsed_receipt.as_ref(),
                            ) {
                                FailureGuardAction::None => {}
                                FailureGuardAction::Nudge {
                                    tool_name,
                                    error_reason,
                                } => {
                                    failure_guard_nudge_now = Some((tool_name, error_reason));
                                    adaptive_think_reason = Some("stuck_recovery");
                                    retry_temperature = Some(0.2);
                                }
                                FailureGuardAction::HardBreak {
                                    tool_name,
                                    error_reason,
                                } => {
                                    failure_guard_break_now = Some((tool_name, error_reason));
                                }
                            }
                        }
                    } else {
                        consecutive_errors = 0;
                        failure_guard.reset();
                        failure_guard_break_now = None;
                        failure_guard_nudge_now = None;
                    }
                    // Update adaptive short-thinking signals: keep fast steps thinking-free
                    // while engaging a bounded 256-token reflection on errors, stuck streaks,
                    // zoomed coordinate inspection, crosshair verification, or deep checkpoints.
                    let focused_now = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("focused_control"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let focused_changed =
                        !focused_now.is_empty() && focused_now != last_focused_ctrl;
                    if !focused_now.is_empty() {
                        last_focused_ctrl = focused_now.to_string();
                    }
                    let is_mutating_gui = matches!(
                        tc.name.as_str(),
                        "click_point"
                            | "drag_point"
                            | "draw_path"
                            | "act_control"
                            | "send_keys"
                            | "paste_text"
                            | "scroll"
                    );
                    if is_mutating_gui {
                        let unmeasured_paste = tc.name == "paste_text"
                            && !is_err
                            && parsed_receipt.as_ref().is_some_and(|v| {
                                v.get("input_dispatched").and_then(|x| x.as_bool()) == Some(true)
                                    && v.get("visual_changed").is_some_and(Value::is_null)
                                    && v.get("effect_verified").and_then(|x| x.as_bool())
                                        != Some(true)
                            });
                        let had_change = !is_err
                            && (focused_changed
                                || parsed_receipt.as_ref().is_some_and(|v| {
                                    v.get("title_changed").and_then(|x| x.as_bool()) == Some(true)
                                        || v.get("active_window_changed").and_then(|x| x.as_bool())
                                            == Some(true)
                                        || v.get("visual_changed").and_then(|x| x.as_bool())
                                            == Some(true)
                                        || v.get("screen_changed").and_then(|x| x.as_bool())
                                            == Some(true)
                                        || v.get("ui_added")
                                            .and_then(|x| x.as_array())
                                            .is_some_and(|a| !a.is_empty())
                                        || v.get("ui_changed")
                                            .and_then(|x| x.as_array())
                                            .is_some_and(|a| !a.is_empty())
                                }));
                        if had_change {
                            no_change_streak = 0;
                        } else if !unmeasured_paste {
                            no_change_streak += 1;
                        }
                    }
                    if failure_guard_nudge_now.is_some() {
                        adaptive_think_reason = Some("stuck_recovery");
                    } else if is_err {
                        adaptive_think_reason = Some("tool_error");
                    } else if tc.name == "zoom_region" {
                        adaptive_think_reason = Some("zoom_inspect");
                    } else if exact_sig_streak == 2 || exact_sig_streak == 3 {
                        adaptive_think_reason = Some("stuck_recovery");
                        retry_temperature = Some(0.2);
                    } else if repeat_count == 1
                        || no_change_streak >= 2
                        || (is_mutating_gui && same_out_streak >= 2)
                    {
                        adaptive_think_reason = Some("stuck_recovery");
                    }
                    if !is_err && is_visual_mutating_tool(&tc.name) {
                        self.mark_visual_dirty(VisualDirtyReason::MutatedAfterVisual);
                    }
                    if !is_err
                        && matches!(
                            tc.name.as_str(),
                            "read_file" | "run_command" | "open_file" | "delegate_worker"
                        )
                    {
                        unread_input_files.clear();
                    }
                    self.history.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": out_text,
                    }));
                    if let Some(img) = img_opt {
                        let mut model_img = img;
                        let mut img_caption =
                            "Here is the captured screenshot from the tool call above.".to_string();
                        if matches!(tc.name.as_str(), "screenshot" | "zoom_region") && !is_err {
                            took_screenshot_this_turn = true;
                            last_missing_crop_pt = None;
                            if tc.name == "screenshot" {
                                screenshot_seq += 1;
                                if let Ok(v) = serde_json::from_str::<Value>(&out_text) {
                                    let region_opt = v
                                        .get("region")
                                        .and_then(|r| r.as_array())
                                        .filter(|a| a.len() == 4)
                                        .and_then(|a| {
                                            Some([
                                                a[0].as_i64()? as i32,
                                                a[1].as_i64()? as i32,
                                                a[2].as_i64()? as i32,
                                                a[3].as_i64()? as i32,
                                            ])
                                        });
                                    if let Some(reg) = region_opt {
                                        let reg_wid = v
                                            .get("window_id")
                                            .and_then(|s| s.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        let reg_win = if !reg_wid.is_empty() {
                                            resolve_window_arg(backend, Some(reg_wid.as_str())).await
                                        } else {
                                            None
                                        };
                                        last_region = Some((reg_win, reg_wid, reg));
                                        model_img =
                                            annotate_region_ruler_0_to_1000(&model_img, reg);
                                        img_caption = format!(
                                            "[LIVE HD REGION ZOOM #{} covering global window X={}..{}, Y={}..{} — read 0..1000 coordinates directly off the bold 4-edge rulers of THIS image ONLY]",
                                            screenshot_seq, reg[0], reg[2], reg[1], reg[3]
                                        );
                                    } else if let Some(wid) = v
                                        .get("window_id")
                                        .and_then(|s| s.as_str())
                                        .filter(|s| !s.is_empty())
                                        .map(|s| s.to_string())
                                    {
                                        let (decorated, gray_opt, _) =
                                            process_window_screenshot_once(
                                                &model_img,
                                                None,
                                                REANCHOR_WORK_WIDTH,
                                            );
                                        if let Some((w, h, gray)) = gray_opt {
                                            let win_sz = window_size_from_receipt_or_gray(
                                                parsed_receipt.as_ref(),
                                                w,
                                                h,
                                            );
                                            latest_state_digest = CompactGrayGrid::from_gray(
                                                wid.clone(),
                                                win_sz,
                                                screenshot_seq,
                                                w,
                                                h,
                                                &gray,
                                            );
                                            let vis_wid = wid.clone();
                                            last_visual = Some(LastVisualFrame {
                                                window_id: wid,
                                                width: w,
                                                height: h,
                                                gray,
                                                captured_at: Instant::now(),
                                            });
                                            last_visual_win =
                                                resolve_window_arg(backend, Some(vis_wid.as_str()))
                                                    .await;
                                        }
                                        model_img = decorated;
                                        last_region = None;
                                        img_caption = format!(
                                            "[LIVE SCREENSHOT #{} — current window state; read normalized 0..1000 coordinates directly off the 100..900 border rulers (red dashed lines = 500,500; NEVER raw pixels) of THIS image ONLY]",
                                            screenshot_seq
                                        );
                                    } else {
                                        last_region = None;
                                    }
                                }
                            }
                        }
                        if !is_err
                            && (tc.name == "inspect_window"
                                || (tc.name == "screenshot"
                                    && !img_caption.starts_with("[LIVE HD REGION ZOOM"))
                                || img_caption.starts_with("[LIVE SCREENSHOT"))
                        {
                            self.visual_dirty = None;
                        }
                        if tc.name == "recall_screen" && !is_err {
                            img_caption = "[RECALLED HISTORICAL SCREENSHOT — read-only memory snapshot from earlier in this session; NOT the current live desktop]".to_string();
                        }
                        if img_caption.starts_with("[LIVE ") {
                            shot_taken_after_last_action = true;
                        }
                        if img_caption.starts_with("[LIVE SCREENSHOT")
                            && backend.available_memory_mb().is_none_or(|mb| mb >= 512)
                        {
                            if let Some(ref lw) = last_visual_win {
                                self.screen_memory
                                    .record_data_url(lw, &model_img, &tc.name, None);
                            }
                        }
                        pending_images.push(PendingImage {
                            url: model_img,
                            caption: img_caption,
                            full_window: None,
                        });
                    }
                    let rec_wid = resolve_cycle_window_id(
                        parsed_args.as_ref(),
                        parsed_receipt.as_ref(),
                        &last_active_win_id,
                    );
                    let parallel_sig = if tc.name == "inspect_window" && !is_err {
                        let out_wid = inspect_window_output_wid(&out_text);
                        let eff_wid = if !out_wid.is_empty() {
                            out_wid
                        } else {
                            rec_wid.as_str()
                        };
                        format!(
                            "{}|out={:016x}",
                            inspect_window_semantic_sig_with_wid(parsed_args.as_ref(), eff_wid),
                            fnv1a_64_str(&out_text)
                        )
                    } else {
                        build_cycle_semantic_sig(
                            &tc.name,
                            parsed_args.as_ref(),
                            parsed_receipt.as_ref(),
                            &rec_wid,
                        )
                    };
                    cycle_records.push(CycleStepRecord {
                        tool: tc.name.clone(),
                        semantic_sig: parallel_sig,
                        window_id: rec_wid,
                        had_change: false,
                        ui_or_title_changed: false,
                        succeeded: !is_err,
                        state_digest: latest_state_digest.clone(),
                    });
                    if is_err {
                        batch_any_err = true;
                        step_had_tool_error = true;
                    }
                    if tc.name == "zoom_region" {
                        step_zoom_or_precision = true;
                    }
                    let par_digest_hash = latest_state_digest
                        .as_ref()
                        .map(|g| subgoal::digest_bytes_hash(&g.pixels));
                    let (par_ms, par_prog) = subgoal::extract_step_milestones(
                        &tc.name,
                        parsed_args.as_ref(),
                        parsed_receipt.as_ref(),
                        is_err,
                        false,
                        &last_active_win_id,
                        last_active_win.as_ref().map(|w| w.title.as_str()).unwrap_or(""),
                        par_digest_hash,
                        steps.len(),
                    );
                    batch_milestones.extend(par_ms);
                    batch_any_verified_progress |= par_prog;
                }
                if cancel.is_cancelled() {
                    return self.abort_interrupted_turn(
                        calls,
                        steps,
                        snapshot_complex_metrics(
                            &tiered_router,
                            &recovery_advisor,
                            &subgoal_tracker,
                        ),
                    );
                }
                if let Some((tool_name, error_reason)) = failure_guard_break_now.take() {
                    tracing::warn!(
                        "agent consecutive-failure circuit breaker triggered (parallel): tool='{}' streak={} err={}",
                        tool_name,
                        failure_guard.streak(),
                        error_reason
                    );
                    self.repair_interrupted_history();
                    let reply = format_failure_guard_reply(&tool_name, &error_reason);
                    self.history
                        .push(json!({"role": "assistant", "content": reply.clone()}));
                    kv.schedule_keepalive(cfg.model.clone(), 450);
                    return AgentRunResult {
                        reply,
                        calls,
                        steps,
                        metrics: snapshot_complex_metrics(
                            &tiered_router,
                            &recovery_advisor,
                            &subgoal_tracker,
                        ),
                        error: None,
                    };
                }
                if consecutive_errors >= 5 {
                    self.reset();
                    return AgentRunResult {
                        reply: "连续多次桌面工具执行失败，已停止本轮。".into(),
                        calls,
                        steps,
                        metrics: snapshot_complex_metrics(
                            &tiered_router,
                            &recovery_advisor,
                            &subgoal_tracker,
                        ),
                        error: None,
                    };
                }
            } else {
                let batch_len = res.tool_calls.len();
                for (tc_idx, tc) in res.tool_calls.iter().enumerate() {
                    if cancel.is_cancelled() {
                        if tc_idx > 0 {
                            for rem in &res.tool_calls[tc_idx..] {
                                self.history.push(json!({
                                    "role": "tool",
                                    "tool_call_id": rem.id,
                                    "content": json!({
                                        "ok": false,
                                        "skipped": true,
                                        "cancelled": true,
                                        "error": format!("skipped batched tool '{}' because turn was cancelled", rem.name)
                                    })
                                    .to_string(),
                                }));
                            }
                        }
                        return self.abort_interrupted_turn(
                            calls,
                            steps,
                            snapshot_complex_metrics(
                                &tiered_router,
                                &recovery_advisor,
                                &subgoal_tracker,
                            ),
                        );
                    }
                    let is_action_tool = matches!(
                        tc.name.as_str(),
                        "launch_app"
                            | "window_action"
                            | "act_control"
                            | "send_keys"
                            | "paste_text"
                            | "scroll"
                            | "click_point"
                            | "drag_point"
                            | "draw_path"
                            | "desktop_overlay"
                            | "edit_file"
                            | "write_file"
                            | "move_file"
                            | "open_file"
                            | "run_command"
                            | "delegate_worker"
                    );
                    if is_action_tool && !telemetry.gate_action(&cancel).await {
                        if tc_idx > 0 {
                            for rem in &res.tool_calls[tc_idx..] {
                                self.history.push(json!({
                                    "role": "tool",
                                    "tool_call_id": rem.id,
                                    "content": json!({
                                        "ok": false,
                                        "skipped": true,
                                        "cancelled": true,
                                        "error": format!("skipped batched tool '{}' because turn was cancelled", rem.name)
                                    })
                                    .to_string(),
                                }));
                            }
                        }
                        return self.abort_interrupted_turn(
                            calls,
                            steps,
                            snapshot_complex_metrics(
                                &tiered_router,
                                &recovery_advisor,
                                &subgoal_tracker,
                            ),
                        );
                    }
                    let mut sig = tool_step_sig(&tc.name, &tc.arguments, &last_active_win_id);
                    steps.push(tc.name.clone());
                    let tool_t0 = Instant::now();
                    let worker_call_started_sys = std::time::SystemTime::now();
                    let mut launched_window_info: Option<WindowInfo> = None;
                    let mut captured_window: Option<WindowInfo> = None;
                    let mut step_observe_motion: Option<MotionRingBuffer> = None;
                    let mut draw_used_saved_shot = false;
                    let mut tool_win_trace = ToolWindowTrace {
                        ctrl_map_fresh_for_win: if ctrl_map_fresh
                            && !telemetry.is_soft_held()
                            && telemetry.soft_hold_epoch() == ctrl_map_hold_epoch
                        {
                            last_active_win.clone()
                        } else {
                            None
                        },
                        ..ToolWindowTrace::default()
                    };
                    let pending_requested_file = if tc.name == "delegate_worker" {
                        has_pending_requested_output_file(
                            prompt,
                            default_cwd.as_deref(),
                            &open_doc_paths,
                            turn_started_sys,
                        )
                    } else {
                        false
                    };
                    let (mut out_text, img_opt, mut is_err) = if tc.name == "delegate_worker"
                        && ((worker_deliverables_done
                            && !final_verify_nudged
                            && !pending_requested_file)
                            || worker_attempts
                                >= if final_verify_nudged || pending_requested_file {
                                    3
                                } else {
                                    2
                                })
                    {
                        (
                            "error: delegate_worker limit reached for this turn (deliverables already produced or max 2 worker invocations reached); reply concisely with the verified status now.".into(),
                            None,
                            true,
                        )
                    } else {
                        match serde_json::from_str::<Value>(&tc.arguments) {
                            Ok(mut args) => {
                                let explicit_wid_opt = match parse_optional_window_id(&args) {
                                    Ok(w) => w.filter(|s| !s.is_empty()),
                                    Err(_) => None,
                                };
                                let needs_live_target = (last_region.is_some()
                                    && matches!(tc.name.as_str(), "click_point" | "drag_point"))
                                    || (last_visual.is_some()
                                        && matches!(
                                            tc.name.as_str(),
                                            "click_point" | "drag_point" | "draw_path"
                                        ))
                                    || (tc.name == "click_point"
                                        && args.get("candidate_id").is_some())
                                    || (tc.name == "paste_text" && visual_only_window)
                                    || (tc.name == "send_keys"
                                        && (visual_only_window || last_visual.is_some()));
                                let live_target_win = if needs_live_target
                                    && parse_optional_window_id(&args).is_ok()
                                {
                                    resolve_window_arg(backend, explicit_wid_opt).await
                                } else {
                                    None
                                };
                                if needs_live_target && parse_optional_window_id(&args).is_ok() {
                                    tool_win_trace.pinned_target = match live_target_win.clone() {
                                        Some(lw) => PinnedTarget::Resolved(Box::new(lw)),
                                        None => PinnedTarget::Failed,
                                    };
                                }
                                if let Some((ref reg_win, ref reg_wid, reg)) = last_region {
                                    let same_region_win = if let Some(ref lw) = live_target_win {
                                        match reg_win {
                                            Some(rw) => lw.same_identity(rw),
                                            None => !reg_wid.is_empty() && lw.id == *reg_wid,
                                        }
                                    } else {
                                        false
                                    };
                                    let hits_known_uia = tc.name == "click_point"
                                        && args
                                            .get("x")
                                            .and_then(|v| v.as_i64())
                                            .zip(args.get("y").and_then(|v| v.as_i64()))
                                            .is_some_and(|(px, py)| {
                                                point_matches_known_control(
                                                    &last_ctrl_map,
                                                    px as i32,
                                                    py as i32,
                                                )
                                            });
                                    if same_region_win
                                        && matches!(tc.name.as_str(), "click_point" | "drag_point")
                                        && !hits_known_uia
                                    {
                                        remap_out_of_region_local_coords(&mut args, reg);
                                    }
                                }
                                let blocked_empty_retry = if matches!(
                                    tc.name.as_str(),
                                    "click_point" | "drag_point"
                                ) && args
                                    .get("refine")
                                    .and_then(|v| v.as_bool())
                                    == Some(false)
                                {
                                    if let Some((mx, my)) = last_missing_crop_pt {
                                        let px = args
                                            .get("x")
                                            .or_else(|| args.get("from_x"))
                                            .and_then(|v| v.as_i64())
                                            .map(|v| v as i32);
                                        let py = args
                                            .get("y")
                                            .or_else(|| args.get("from_y"))
                                            .and_then(|v| v.as_i64())
                                            .map(|v| v as i32);
                                        matches!((px, py), (Some(x), Some(y)) if (x - mx).abs() <= 20 && (y - my).abs() <= 20)
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                };
                                let blocked_stale_dup_drag = if tc.name == "drag_point" {
                                    let fx = args.get("from_x").and_then(|v| v.as_i64());
                                    let fy = args.get("from_y").and_then(|v| v.as_i64());
                                    let tx = args.get("to_x").and_then(|v| v.as_i64());
                                    let ty = args.get("to_y").and_then(|v| v.as_i64());
                                    let tgt = args
                                        .get("target")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    match (fx, fy, tx, ty) {
                                        (Some(fx), Some(fy), Some(tx), Some(ty)) => {
                                            is_stale_duplicate_drag(
                                                last_succeeded_drag.as_ref(),
                                                tgt,
                                                fx as i32,
                                                fy as i32,
                                                tx as i32,
                                                ty as i32,
                                            )
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                };
                                let blocked_worker_poll = tc.name == "worker_jobs"
                                    && matches!(
                                        args.get("action")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("status")
                                            .trim(),
                                        "status" | "list"
                                    )
                                    && worker_status_polls >= 1;
                                let is_reload_keys = tc.name == "send_keys"
                                    && is_browser_reload_send_keys(&args);
                                let blocked_reload_spam =
                                    is_reload_keys && reload_key_attempts >= 2;
                                let blocked_unread_file_typing = !unread_input_files.is_empty()
                                    && !input_file_grounding_nudged
                                    && is_non_url_gui_typing_call(&tc.name, &args);
                                let spreadsheet_target_wid = args
                                    .get("window_id")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(last_active_win_id.as_str());
                                let blocked_blind_spreadsheet_typing = tc.name == "send_keys"
                                    && !spreadsheet_target_wid.is_empty()
                                    && spreadsheet_needs_cell_nav.contains(spreadsheet_target_wid)
                                    && !prompt_explicitly_mentions_a1(prompt)
                                    && is_blind_spreadsheet_value_send_keys(&args);
                                let blocked_blind_document_typing = tc.name == "send_keys"
                                    && !spreadsheet_target_wid.is_empty()
                                    && document_needs_target_nav.contains(spreadsheet_target_wid)
                                    && is_blind_spreadsheet_value_send_keys(&args);
                                let current_plain_typed = if tc.name == "send_keys"
                                    && is_blind_spreadsheet_value_send_keys(&args)
                                {
                                    args.get("text")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(|s| (spreadsheet_target_wid.to_string(), s.to_string()))
                                } else {
                                    None
                                };
                                let blocked_consecutive_dup_typing = current_plain_typed
                                    .as_ref()
                                    .is_some_and(|cur| last_plain_typed_text.as_ref() == Some(cur));
                                let blocked_post_mismatch_typing = last_click_mismatch
                                    .as_ref()
                                    .is_some_and(|(mw, _, _)| {
                                        !mw.is_empty()
                                            && mw == spreadsheet_target_wid
                                            && ((tc.name == "send_keys"
                                                && is_blind_spreadsheet_value_send_keys(&args))
                                                || tc.name == "paste_text")
                                    });
                                if blocked_unread_file_typing {
                                    input_file_grounding_nudged = true;
                                    let paths_preview = unread_input_files
                                        .iter()
                                        .take(3)
                                        .map(|p| format!("\"{}\"", p.display()))
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    let read_hint = if cfg.worker.is_some() {
                                        "Call `delegate_worker(...)` FIRST to read the referenced local input file(s) and write any requested local output file(s), then complete the live browser/GUI form using those verified values."
                                    } else {
                                        "Call `read_file(...)` FIRST to read the exact contents of the referenced local input file(s) before typing or submitting anything in the window."
                                    };
                                    (
                                        format!(
                                            "error: BLOCKED premature GUI text entry before reading referenced local input file(s) [{}]. {} NEVER invent or guess form values from memory.",
                                            paths_preview, read_hint
                                        ),
                                        None,
                                        true,
                                    )
                                } else if blocked_post_mismatch_typing {
                                    let (mw, intended, actual) = last_click_mismatch
                                        .as_ref()
                                        .cloned()
                                        .unwrap_or_default();
                                    (
                                        format!(
                                            "error: BLOCKED blind text entry after click mismatch on window '{}' — previous click aimed at '{}' but landed on '{}', and focus has NOT been moved yet. Navigate to '{}' FIRST (using arrow keys, inspect_window + act_control, or zoomed screenshot(region=...) + click_point) before typing.",
                                            mw, intended, actual, intended
                                        ),
                                        None,
                                        true,
                                    )
                                } else if blocked_consecutive_dup_typing {
                                    let val_preview: String = current_plain_typed
                                        .as_ref()
                                        .map(|(_, t)| t.chars().take(32).collect())
                                        .unwrap_or_default();
                                    (
                                        format!(
                                            "error: BLOCKED consecutive duplicate send_keys(text='{}') on the same window (window_id={}) — you already typed that exact text on the immediately preceding step without pressing Enter/Tab or moving focus; repeating it would duplicate/concatenate the value (e.g. '{}{}' ). Press Enter/Tab to commit, take a screenshot to verify, or move focus first.",
                                            val_preview, spreadsheet_target_wid, val_preview, val_preview
                                        ),
                                        None,
                                        true,
                                    )
                                } else if blocked_blind_spreadsheet_typing {
                                    let val_preview: String = args
                                        .get("text")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .chars()
                                        .take(32)
                                        .collect();
                                    (
                                        format!(
                                            "error: BLOCKED blind cell text entry '{}' immediately after opening/focusing spreadsheet window (window_id={}) — the active cell defaults to A1 (often a column header). Navigate to the destination cell FIRST (click/fill the Name Box + Enter, press Ctrl+G + Enter, or click the target cell) before typing values.",
                                            val_preview, spreadsheet_target_wid
                                        ),
                                        None,
                                        true,
                                    )
                                } else if blocked_blind_document_typing {
                                    let val_preview: String = args
                                        .get("text")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .chars()
                                        .take(32)
                                        .collect();
                                    (
                                        format!(
                                            "error: BLOCKED blind text entry '{}' immediately after opening existing document window (window_id={}) — the cursor defaults to the very beginning of the document (often the title/heading). Open Find & Replace (Ctrl+H), click the target location, or move the cursor (e.g. Ctrl+End / arrow keys) FIRST before typing text.",
                                            val_preview, spreadsheet_target_wid
                                        ),
                                        None,
                                        true,
                                    )
                                } else if blocked_worker_poll {
                                    worker_status_polls += 1;
                                    stopped_by_repeat = true;
                                    hard_block_repeat = true;
                                    (
                                        json!({
                                            "ok": false,
                                            "poll_blocked": true,
                                            "hint": "BLOCKED: You already checked background worker status in this turn and the job is still running/queued. Do NOT poll worker_jobs(status) in a loop — reply concisely to the user now with the latest reported stage."
                                        })
                                        .to_string(),
                                        None,
                                        true,
                                    )
                                } else if blocked_reload_spam {
                                    reload_key_attempts += 1;
                                    stopped_by_repeat = true;
                                    hard_block_repeat = true;
                                    (
                                        json!({
                                            "ok": false,
                                            "reload_spam_blocked": true,
                                            "hint": "BLOCKED: You already refreshed this page twice without progress. Stop pressing F5/Ctrl+Shift+R — this is a network/proxy/loading stall, not stale cache. Report what you observed clearly or help diagnose proxy/network."
                                        })
                                        .to_string(),
                                        None,
                                        true,
                                    )
                                } else if let Some((mx, my)) = blocked_stale_dup_drag {
                                    (
                                        json!({
                                            "ok": false,
                                            "stale_duplicate_drag": true,
                                            "already_moved_to": [mx, my],
                                            "hint": format!(
                                                "BLOCKED: You JUST executed this exact drag_point and it ALREADY moved the element to [{}, {}] (visual_changed=true)! Do NOT repeat identical pre-move coordinates. Look carefully at the LATEST screenshot (or call screenshot(region=[...]) centered around y={} if you want a closer look): if the element is now aligned or in place, STOP and reply concisely to the user now; only drag again starting from its NEW position [{}, {}] if a clear remaining offset is genuinely visible.",
                                                mx, my, my, mx, my
                                            )
                                        })
                                        .to_string(),
                                        None,
                                        true,
                                    )
                                } else if blocked_empty_retry {
                                    (
                                        "error: those exact coordinates were JUST verified EMPTY by 1:1 zoomed crop — do NOT retry the same empty spot with refine=false! Re-read X from the top/bottom 100..900 rulers and Y from the left/right 100..900 rulers (or call screenshot(region=...) to inspect the area) and target the real coordinates.".into(),
                                        None,
                                        true,
                                    )
                                } else {
                                    let (act_kind, act_summary) =
                                        describe_agent_tool_step(&tc.name, &args);
                                    telemetry.emit(act_kind, act_summary, "");
                                    tracing::info!(
                                        "agent tool call: {} args={}",
                                        tc.name,
                                        tc.arguments
                                    );
                                    let ptr_ref = last_pointer
                                        .as_ref()
                                        .filter(|(_, _, ts)| {
                                            ts.elapsed() <= Duration::from_secs(15)
                                        })
                                        .and_then(|(w, ov, _)| {
                                            let (x, y) = ov.primary_point()?;
                                            Some((w.as_str(), x, y))
                                        });
                                    let target_wid_hint = args
                                        .get("window_id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(last_active_win_id.as_str());
                                    let just_zoomed_now = just_zoomed_win
                                        .as_ref()
                                        .is_some_and(|(zw, ts)| {
                                            (zw == target_wid_hint || target_wid_hint.is_empty())
                                                && ts.elapsed() <= Duration::from_secs(20)
                                        });
                                    let escalate_refine_now = visual_noop_streak >= 1
                                        || nearby_noop_streak >= 1
                                        || missing_crop_streak >= 1;
                                    // Resolve optional Set-of-Mark `candidate_id` to exact 0..1000 center
                                    // only when the cached badges match the live target window identity.
                                    let mut resolved_args = args.clone();
                                    if tc.name == "click_point" {
                                        if let Some(cid) = resolved_args
                                            .get("candidate_id")
                                            .and_then(|v| v.as_u64())
                                            .map(|n| n as usize)
                                        {
                                            let som_same_win = if let Some(ref lw) = live_target_win
                                            {
                                                match last_som_win.as_ref() {
                                                    Some(sw) => lw.same_identity(sw),
                                                    None => {
                                                        !last_som_win_id.is_empty()
                                                            && lw.id == last_som_win_id
                                                    }
                                                }
                                            } else {
                                                false
                                            };
                                            if som_same_win {
                                                if let Some(cand) = last_som_candidates
                                                    .iter()
                                                    .find(|c| c.id == cid)
                                                {
                                                    resolved_args["x"] = json!(cand.cx);
                                                    resolved_args["y"] = json!(cand.cy);
                                                    resolved_args["refine"] = json!(false);
                                                }
                                            }
                                        }
                                    }
                                    let saved_draw_shot_ref = if tc.name == "draw_path" {
                                        prior_shot.as_ref().filter(|s| {
                                            history_has_live_image_at(
                                                &self.history,
                                                s.history_image,
                                            )
                                        })
                                    } else {
                                        None
                                    };
                                    draw_used_saved_shot = tc.name == "draw_path"
                                        && last_visual.is_none()
                                        && saved_draw_shot_ref.is_some();
                                    // For `paste_text` and `send_keys`, only route through
                                    // pure-visual mode when the resolved live target matches the
                                    // known visual window identity (never inherit another window's
                                    // visual mode or a screenshot taken of an ordinary editor).
                                    let tool_visual_only =
                                        if matches!(tc.name.as_str(), "paste_text" | "send_keys") {
                                            let matches_session =
                                                live_target_win.as_ref().is_some_and(|lw| {
                                                    match last_active_win.as_ref() {
                                                        Some(sw) => lw.same_identity(sw),
                                                        None => {
                                                            !last_active_win_id.is_empty()
                                                                && lw.id == last_active_win_id
                                                        }
                                                    }
                                                });
                                            if tc.name == "paste_text" {
                                                visual_only_window && matches_session
                                            } else {
                                                let visual_matches_live = live_target_win
                                                    .as_ref()
                                                    .is_some_and(|lw| {
                                                        last_visual_win.as_ref().is_some_and(|vw| {
                                                            lw.same_identity(vw)
                                                        })
                                                    });
                                                (visual_only_window && matches_session)
                                                    || visual_matches_live
                                            }
                                        } else {
                                            visual_only_window || last_visual.is_some()
                                        };
                                    let last_visual_for_tool = if live_target_win
                                        .as_ref()
                                        .zip(last_visual_win.as_ref())
                                        .is_some_and(|(lw, vw)| !lw.same_identity(vw))
                                    {
                                        None
                                    } else {
                                        last_visual.as_ref()
                                    };
                                    Box::pin(execute_agent_tool(
                                        backend,
                                        kv,
                                        cfg,
                                        &tc.name,
                                        &resolved_args,
                                        prompt,
                                        default_cwd.as_deref(),
                                        &open_doc_paths,
                                        &last_ctrl_map,
                                        last_visual_for_tool,
                                        saved_draw_shot_ref,
                                        ptr_ref,
                                        (had_prior_turn_history || handoff.is_some())
                                            && !took_screenshot_this_turn,
                                        just_zoomed_now,
                                        escalate_refine_now,
                                        tool_visual_only,
                                        include_vision,
                                        tc_idx + 1 < batch_len,
                                        Some(&mut captured_window),
                                        workers,
                                        async_worker_enabled,
                                        telemetry,
                                        cancel.clone(),
                                        Some(&mut launched_window_info),
                                        Some(&mut tool_win_trace),
                                        Some(&mut step_observe_motion),
                                        self.system_audio.as_deref(),
                                        Some(self.screen_memory.as_ref()),
                                    ))
                                    .await
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "agent tool call '{}' had malformed/truncated JSON arguments ({} bytes): {}",
                                    tc.name,
                                    tc.arguments.len(),
                                    e
                                );
                                retry_temperature = Some(0.2);
                                let hint = if tc.name == "draw_path" || !cfg.shell_actions {
                                    "Leave assistant text completely EMPTY before the tool call, keep JSON compact, and split multi-object drawings into smaller separate draw_path calls (e.g. one object per call)."
                                } else {
                                    "If writing a long script/report, split it cleanly into smaller chunks using write_file(path=..., append=true) or delegate to delegate_worker."
                                };
                                (
                                    format!(
                                        "error: tool '{}' arguments JSON was truncated or malformed ({}). {}",
                                        tc.name, e, hint
                                    ),
                                    None,
                                    true,
                                )
                            }
                        }
                    };
                    let tool_ms = tool_t0.elapsed().as_millis() as u64;
                    telemetry.record_tool_call(&tc.name, tool_ms, !is_err, 1);
                    if tc.name == "worker_jobs" && !is_err {
                        let act = serde_json::from_str::<Value>(&tc.arguments)
                            .ok()
                            .and_then(|v| {
                                v.get("action")
                                    .and_then(|a| a.as_str())
                                    .map(|s| s.trim().to_string())
                            })
                            .unwrap_or_else(|| "status".into());
                        if matches!(act.as_str(), "status" | "list") {
                            worker_status_polls += 1;
                        } else {
                            worker_status_polls = 0;
                        }
                    } else if tc.name == "delegate_worker" && !is_err {
                        worker_status_polls = 0;
                    }
                    if tc.name == "send_keys" && !is_err {
                        if let Ok(a) = serde_json::from_str::<Value>(&tc.arguments) {
                            if is_browser_reload_send_keys(&a) {
                                let title_changed = serde_json::from_str::<Value>(&out_text)
                                    .ok()
                                    .and_then(|v| {
                                        v.get("title_changed").and_then(|x| x.as_bool())
                                    })
                                    .unwrap_or(false);
                                if title_changed {
                                    reload_key_attempts = 0;
                                } else {
                                    reload_key_attempts += 1;
                                }
                            } else {
                                reload_key_attempts = 0;
                            }
                        }
                    } else if is_action_tool && tc.name != "screenshot" {
                        reload_key_attempts = 0;
                    }
                    if !is_err {
                        if tc.name == "window_action" {
                            if let Ok(a) = serde_json::from_str::<Value>(&tc.arguments) {
                                if a.get("action").and_then(|v| v.as_str()) == Some("focus") {
                                    let resolved_fwid = a
                                        .get("window_id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                        .or_else(|| {
                                            serde_json::from_str::<Value>(&out_text)
                                                .ok()
                                                .and_then(|v| {
                                                    v.get("active_window_id")
                                                        .and_then(|x| x.as_str())
                                                        .map(str::to_string)
                                                })
                                        });
                                    if let Some(wid) = resolved_fwid {
                                        if out_text.contains("Name Box")
                                            || out_text.contains("名称框")
                                            || out_text.contains("Formula Bar")
                                            || out_text.contains("编辑栏")
                                        {
                                            known_spreadsheet_windows.insert(wid.clone());
                                        }
                                        if known_spreadsheet_windows.contains(&wid) {
                                            spreadsheet_needs_cell_nav.insert(wid);
                                        }
                                    }
                                }
                            }
                        } else if matches!(
                            tc.name.as_str(),
                            "act_control" | "click_point" | "drag_point"
                        ) {
                            let nav_wid = serde_json::from_str::<Value>(&tc.arguments)
                                .ok()
                                .and_then(|a| {
                                    a.get("window_id")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string)
                                })
                                .unwrap_or_else(|| last_active_win_id.clone());
                            if !nav_wid.is_empty() {
                                spreadsheet_needs_cell_nav.remove(&nav_wid);
                                document_needs_target_nav.remove(&nav_wid);
                            }
                        } else if tc.name == "send_keys" {
                            if let Ok(a) = serde_json::from_str::<Value>(&tc.arguments) {
                                let nav_wid = a
                                    .get("window_id")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .unwrap_or_else(|| last_active_win_id.clone());
                                if !is_blind_spreadsheet_value_send_keys(&a) {
                                    if !nav_wid.is_empty() {
                                        spreadsheet_needs_cell_nav.remove(&nav_wid);
                                        document_needs_target_nav.remove(&nav_wid);
                                    }
                                    last_plain_typed_text = None;
                                } else if let Some(t) = a
                                    .get("text")
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    last_plain_typed_text = Some((nav_wid, t.to_string()));
                                }
                                if !visual_only_window {
                                    if is_undo_shortcut_send_keys(&a) {
                                        doc_backspace_steps = 0;
                                    } else if has_plain_backspace_or_delete_chord(&a) {
                                        doc_backspace_steps += 1;
                                    }
                                }
                            } else {
                                last_plain_typed_text = None;
                            }
                        }
                    }
                    if tc.name != "send_keys" {
                        last_plain_typed_text = None;
                    }
                    if !is_err
                        && matches!(
                            tc.name.as_str(),
                            "read_file" | "run_command" | "open_file" | "delegate_worker"
                        )
                    {
                        unread_input_files.clear();
                    }
                    if tc.name == "delegate_worker" {
                        // Only count actual worker executions (not fast path-typo validation errors).
                        if let Ok(v) = serde_json::from_str::<Value>(&out_text) {
                            worker_attempts += 1;
                            if v.get("timed_out").and_then(|x| x.as_bool()) == Some(true) {
                                worker_timed_out = true;
                            }
                            if !is_err {
                                if v.get("async").and_then(|x| x.as_bool()) == Some(true)
                                    && v.get("accepted").and_then(|x| x.as_bool()) == Some(true)
                                {
                                    worker_async_started = true;
                                } else if v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
                                    let has_files = v
                                        .get("created_files")
                                        .and_then(|x| x.as_array())
                                        .map(|a| !a.is_empty())
                                        .unwrap_or(false);
                                    let still_missing_requested_file =
                                        has_pending_requested_output_file(
                                            prompt,
                                            default_cwd.as_deref(),
                                            &open_doc_paths,
                                            turn_started_sys,
                                        );
                                    if has_files && !still_missing_requested_file {
                                        worker_deliverables_done = true;
                                    } else if still_missing_requested_file {
                                        worker_deliverables_done = false;
                                    }
                                    if v.get("opened_file")
                                        .and_then(|x| x.as_str())
                                        .map(|s| !s.is_empty())
                                        .unwrap_or(false)
                                    {
                                        worker_already_opened = true;
                                    }
                                    if let Some(wd) = v
                                        .get("workdir")
                                        .and_then(|x| x.as_str())
                                        .filter(|s| !s.trim().is_empty())
                                    {
                                        let created_list: Vec<String> = v
                                            .get("created_files")
                                            .and_then(|x| x.as_array())
                                            .map(|arr| {
                                                arr.iter()
                                                    .filter_map(|it| it.as_str().map(str::to_string))
                                                    .collect()
                                            })
                                            .unwrap_or_default();
                                        if let Some(manifest) = subgoal::build_worker_artifact_manifest(
                                            std::path::Path::new(wd),
                                            &created_list,
                                            worker_call_started_sys,
                                            subgoal::DEFAULT_ARTIFACT_MANIFEST_LIMIT,
                                        ) {
                                            batch_worker_manifests.push(manifest);
                                        }
                                    }
                                }
                            }
                        }
                    } else if worker_deliverables_done {
                        post_worker_total_steps += 1;
                        let is_redundant_inspect_or_reopen = matches!(
                            tc.name.as_str(),
                            "launch_app"
                                | "list_windows"
                                | "open_file"
                                | "preview_doc"
                                | "inspect_window"
                                | "screenshot"
                        );
                        if is_redundant_inspect_or_reopen {
                            post_worker_churn_steps += 1;
                        } else if !is_err
                            && matches!(
                                tc.name.as_str(),
                                "click_point"
                                    | "drag_point"
                                    | "draw_path"
                                    | "act_control"
                                    | "send_keys"
                                    | "paste_text"
                                    | "scroll"
                            )
                        {
                            // Active live GUI steps after a worker call indicate a two-stage
                            // cross-app workflow (not post-deliverable inspect/reopen churn).
                            post_worker_churn_steps = 0;
                            worker_deliverables_done = false;
                        }
                    }
                    if tc.name == "drag_point"
                        && is_err
                        && moved_this_turn
                        && out_text.contains("\"no_op\":true")
                    {
                        is_err = false;
                        out_text = json!({
                            "ok": true,
                            "no_op": true,
                            "already_aligned": true,
                            "hint": "from == to (<=2-unit micro-drag) AFTER an earlier move already succeeded in this turn — that item is already in place. Stop micro-nudging it and proceed to any remaining steps (or reply concisely if every requested item is complete)."
                        })
                        .to_string();
                    }
                    let mut launch_parsed_receipt: Option<Value> = None;
                    let receipt_cancelled_or_not_ok = !is_err
                        && serde_json::from_str::<Value>(&out_text)
                            .ok()
                            .is_some_and(|v| {
                                v.get("cancelled_by_user").and_then(|x| x.as_bool()) == Some(true)
                                    || v.get("ok").and_then(|x| x.as_bool()) == Some(false)
                            });
                    let partial_input_mutated = (is_err || receipt_cancelled_or_not_ok)
                        && serde_json::from_str::<Value>(&out_text)
                            .ok()
                            .is_some_and(|v| {
                                (tc.name == "paste_text"
                                    && v.get("input_dispatched").and_then(|x| x.as_bool())
                                        == Some(true))
                                    || (tc.name == "send_keys"
                                        && v.get("sent").and_then(|x| x.as_u64()).unwrap_or(0) > 0)
                            });
                    if (is_action_tool && !is_err && !receipt_cancelled_or_not_ok)
                        || partial_input_mutated
                    {
                        telemetry.record_action();
                        action_since_last_shot = true;
                        shot_taken_after_last_action = false;
                        last_missing_crop_pt = None;
                        if draw_used_saved_shot {
                            used_saved_draw_shot = true;
                        }
                        let receipt_val = serde_json::from_str::<Value>(&out_text).ok();
                        let mut step_non_launch_succeeded = false;
                        if tc.name == "launch_app" {
                            if let Some(launched_path) = serde_json::from_str::<Value>(&tc.arguments)
                                .ok()
                                .and_then(|v| v.get("name").and_then(|x| x.as_str()).map(str::to_string))
                            {
                                let cleaned = launched_path.trim().trim_matches('"').trim_matches('\'');
                                let p = std::path::Path::new(cleaned);
                                if (cleaned.contains('\\') || cleaned.contains('/'))
                                    && p.is_file()
                                    && !open_doc_paths.iter().any(|x| x == cleaned)
                                {
                                    open_doc_paths.push(cleaned.to_string());
                                }
                            }
                            let reused_opt = receipt_val
                                .as_ref()
                                .and_then(|v| v.get("reused_existing").and_then(|x| x.as_bool()));
                            let already_focused = receipt_val
                                .as_ref()
                                .and_then(|v| v.get("already_focused").and_then(|x| x.as_bool()));
                            let focused_after = receipt_val
                                .as_ref()
                                .and_then(|v| v.get("focused_after").and_then(|x| x.as_bool()));
                            let wid_opt = receipt_val
                                .as_ref()
                                .and_then(|v| v.get("window_id").and_then(|x| x.as_str()))
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            launch_evidence.record(
                                launched_window_info.as_ref(),
                                reused_opt,
                                focused_after,
                            );

                            let prev_last_region = last_region.take();
                            if let Some(wid) = wid_opt {
                                if args_for_spreadsheet_launch(&tc.arguments)
                                    || launched_window_info
                                        .as_ref()
                                        .and_then(|w| w.doc_path.as_deref())
                                        .is_some_and(arg_looks_like_spreadsheet_path)
                                {
                                    known_spreadsheet_windows.insert(wid.to_string());
                                    spreadsheet_needs_cell_nav.insert(wid.to_string());
                                }
                                if args_for_rich_doc_launch(&tc.arguments)
                                    || launched_window_info
                                        .as_ref()
                                        .and_then(|w| w.doc_path.as_deref())
                                        .is_some_and(arg_looks_like_rich_doc_path)
                                {
                                    document_needs_target_nav.insert(wid.to_string());
                                }
                                let identity_changed = window_identity_changed(
                                    last_active_win.as_ref(),
                                    &last_active_win_id,
                                    launched_window_info.as_ref(),
                                    wid,
                                ) || last_active_win_id.is_empty()
                                    || reused_opt == Some(false);
                                let focus_contradicted =
                                    focused_after == Some(false) && wid == last_active_win_id;
                                let cached_visual_other_win = last_visual
                                    .as_ref()
                                    .is_some_and(|lv| {
                                        window_identity_changed(
                                            last_visual_win.as_ref(),
                                            &lv.window_id,
                                            launched_window_info.as_ref(),
                                            wid,
                                        )
                                    })
                                    || prior_shot
                                        .as_ref()
                                        .is_some_and(|s| s.window.id != wid)
                                    || latest_turn_shot
                                        .as_ref()
                                        .is_some_and(|s| s.window.id != wid)
                                    || just_zoomed_win
                                        .as_ref()
                                        .is_some_and(|(zw, _)| zw != wid)
                                    || prev_last_region
                                        .as_ref()
                                        .is_some_and(|(_, rw, _)| !rw.is_empty() && rw != wid);
                                let should_invalidate = identity_changed
                                    || focus_contradicted
                                    || already_focused != Some(true)
                                    || cached_visual_other_win;
                                if should_invalidate {
                                    last_ctrl_map.clear();
                                    ctrl_map_fresh = false;
                                    last_visual = None;
                                    last_visual_win = None;
                                    prior_shot = None;
                                    latest_turn_shot = None;
                                    latest_state_digest = None;
                                    last_pointer = None;
                                    last_region = None;
                                    last_som_candidates.clear();
                                    last_som_win_id.clear();
                                    last_som_win = None;
                                    just_zoomed_win = None;
                                    visual_only_window = false;
                                    skip_uia_diff_canvas = false;
                                    failure_guard.reset();
                                }
                                match focused_after {
                                    Some(true) => {
                                        last_active_win_id = wid.to_string();
                                        last_active_win = tool_win_trace
                                            .observed_active
                                            .clone()
                                            .or_else(|| launched_window_info.clone());
                                    }
                                    None if should_invalidate => {
                                        last_active_win_id.clear();
                                        last_active_win = None;
                                    }
                                    Some(false) if wid == last_active_win_id => {
                                        last_active_win_id.clear();
                                        last_active_win = None;
                                    }
                                    _ => {}
                                }
                            }
                            launch_parsed_receipt = receipt_val;
                        } else if non_launch_action_tool_succeeded(
                            &tc.name,
                            is_err,
                            &out_text,
                            receipt_val.as_ref(),
                        ) {
                            step_non_launch_succeeded = true;
                            non_launch_action_succeeded = true;
                        }
                        if let Ok(parsed_args) = serde_json::from_str::<Value>(&tc.arguments) {
                            if !is_err
                                && final_verify::is_commit_tool_call(
                                    &tc.name,
                                    &parsed_args,
                                    &last_ctrl_map,
                                )
                            {
                                commit_action_performed = true;
                            }
                            if !is_err
                                && final_verify::is_explicit_save_tool_call(
                                    &tc.name,
                                    &parsed_args,
                                    &last_ctrl_map,
                                )
                            {
                                saw_explicit_save_after_edit = true;
                            } else if matches!(
                                tc.name.as_str(),
                                "paste_text" | "draw_path" | "send_keys"
                            ) || (tc.name == "act_control"
                                && parsed_args.get("action").and_then(|v| v.as_str())
                                    == Some("fill"))
                            {
                                edited_gui_content = true;
                                saw_explicit_save_after_edit = false;
                            }
                        }
                        if !is_err
                            && matches!(
                                tc.name.as_str(),
                                "click_point" | "drag_point" | "draw_path"
                            )
                        {
                            visual_mutations += 1;
                        }
                        if step_non_launch_succeeded
                            && matches!(tc.name.as_str(), "drag_point" | "send_keys")
                            && !out_text.contains("\"no_op\":true")
                        {
                            moved_this_turn = true;
                        }
                        if !is_err && tc.name == "drag_point" {
                            if let (Ok(v), Ok(a)) = (
                                serde_json::from_str::<Value>(&out_text),
                                serde_json::from_str::<Value>(&tc.arguments),
                            ) {
                                let win_changed = v
                                    .get("active_window_changed")
                                    .and_then(|x| x.as_bool())
                                    .unwrap_or(false);
                                if !win_changed
                                    && v.get("visual_changed").and_then(|x| x.as_bool())
                                        == Some(true)
                                {
                                    if let (Some(fx), Some(fy), Some(tx), Some(ty), Some(mv)) = (
                                        a.get("from_x").and_then(|x| x.as_i64()),
                                        a.get("from_y").and_then(|x| x.as_i64()),
                                        a.get("to_x").and_then(|x| x.as_i64()),
                                        a.get("to_y").and_then(|x| x.as_i64()),
                                        v.get("moved_to").and_then(|x| x.as_array()),
                                    ) {
                                        if let (Some(mx), Some(my)) = (
                                            mv.first().and_then(|x| x.as_i64()),
                                            mv.get(1).and_then(|x| x.as_i64()),
                                        ) {
                                            let tgt = a
                                                .get("target")
                                                .and_then(|x| x.as_str())
                                                .unwrap_or("");
                                            last_succeeded_drag = Some((
                                                normalize_drag_target(tgt),
                                                fx as i32,
                                                fy as i32,
                                                tx as i32,
                                                ty as i32,
                                                mx as i32,
                                                my as i32,
                                            ));
                                        }
                                    }
                                } else if win_changed {
                                    last_succeeded_drag = None;
                                }
                            }
                        } else {
                            last_succeeded_drag = None;
                        }
                    }
                    let is_last_in_batch = tc_idx + 1 == batch_len;
                    let is_closing_window_action = tc.name == "window_action"
                        && serde_json::from_str::<Value>(&tc.arguments)
                            .ok()
                            .and_then(|v| {
                                v.get("action")
                                    .and_then(|a| a.as_str())
                                    .map(|s| matches!(s, "close" | "closeAll" | "minimize"))
                            })
                            .unwrap_or(false);
                    // Only skip post-close UI diff when the close succeeded cleanly; if the
                    // target stayed open (e.g. unsaved-changes confirmation modal), run
                    // attach_ui_diff so `dialog_controls` surfaces the modal's buttons right away.
                    let skip_ui_diff = is_closing_window_action
                        && serde_json::from_str::<Value>(&out_text)
                            .ok()
                            .map(|v| {
                                let still_open = v
                                    .get("still_open")
                                    .and_then(|b| b.as_bool())
                                    .unwrap_or(false);
                                let rem = v
                                    .get("remaining_count")
                                    .and_then(|n| n.as_u64())
                                    .unwrap_or(0);
                                !still_open && rem == 0
                            })
                            .unwrap_or(true);
                    let drag_switched_win = tc.name == "drag_point"
                        && out_text.contains("\"active_window_changed\":true");
                    let is_pure_visual_send_keys = tc.name == "send_keys"
                        && skip_uia_diff_canvas
                        && !out_text.contains("\"has_modifier\":true")
                        && !out_text.contains("\"title_changed\":true")
                        && !out_text.contains("\"active_window_changed\":true");
                    let pure_visual_action_same_win = (skip_uia_diff_canvas
                        && matches!(tc.name.as_str(), "click_point" | "drag_point" | "scroll")
                        && !out_text.contains("\"active_window_changed\":true"))
                        || is_pure_visual_send_keys;
                    let launch_focused = tc.name == "launch_app"
                        && out_text.contains("\"focused_after\":true");
                    let should_run_ui_diff = !is_err
                        && is_last_in_batch
                        && !skip_ui_diff
                        && !pure_visual_action_same_win
                        && (drag_switched_win
                            || launch_focused
                            || matches!(
                                tc.name.as_str(),
                                "act_control"
                                    | "click_point"
                                    | "send_keys"
                                    | "paste_text"
                                    | "scroll"
                                    | "window_action"
                            ));
                    // Overlap post-action window capture + ruler annotation + async `vision_preencode`
                    // concurrently with `attach_ui_diff` (which runs a 100-250ms UIA/AT-SPI2 crawl on
                    // hybrid windows) so visual encoding begins before UIA diff returns.
                    type PreCapturedVisual = (
                        WindowInfo,
                        String,
                        Option<(u32, u32, Vec<u8>)>,
                        bool,
                        Vec<SomCandidate>,
                        Option<[i32; 4]>,
                    );
                    let mut pre_captured_auto: Option<PreCapturedVisual> = None;
                    let can_overlap_visual = should_run_ui_diff
                        && include_vision
                        && img_opt.is_none()
                        && (pending_images.is_empty()
                            || matches!(tc.name.as_str(), "draw_path" | "drag_point"))
                        && matches!(
                            tc.name.as_str(),
                            "click_point" | "drag_point" | "draw_path" | "scroll" | "send_keys"
                        )
                        && (took_screenshot_this_turn
                            || matches!(tc.name.as_str(), "draw_path" | "drag_point"))
                        && (visual_only_window
                            || last_visual.is_some()
                            || matches!(tc.name.as_str(), "draw_path" | "drag_point"));
                    let (overlap_target_wid, overlap_ptr_overlay): (
                        Option<String>,
                        Option<PointerOverlay>,
                    ) = if can_overlap_visual {
                        serde_json::from_str::<Value>(&out_text)
                            .ok()
                            .and_then(|v| {
                                let cancelled_gate = v
                                    .get("cancelled_by_user")
                                    .and_then(|x| x.as_bool())
                                    .unwrap_or(false);
                                let is_hover = v
                                    .get("button")
                                    .and_then(|x| x.as_str())
                                    .is_some_and(|b| b.eq_ignore_ascii_case("hover"));
                                let switched = v.get("title_changed").and_then(|x| x.as_bool())
                                    == Some(true)
                                    || v.get("active_window_changed")
                                        .and_then(|x| x.as_bool())
                                        == Some(true);
                                if cancelled_gate || is_hover || switched {
                                    return None;
                                }
                                let wid = v
                                    .get("active_window_id")
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        v.get("window_id")
                                            .and_then(|x| x.as_str())
                                            .filter(|s| !s.is_empty())
                                    })?
                                    .to_string();
                                let ptr = PointerOverlay::from_tool_receipt(&tc.name, &v);
                                Some((Some(wid), ptr))
                            })
                            .unwrap_or((None, None))
                    } else {
                        (None, None)
                    };
                    let mut ui_diff_queried_active = false;
                    if should_run_ui_diff {
                        let pre_diff_hold_epoch = telemetry.soft_hold_epoch();
                        let baseline_fresh = ctrl_map_fresh
                            && !telemetry.is_soft_held()
                            && pre_diff_hold_epoch == ctrl_map_hold_epoch;
                        let prev_session_win_id = last_active_win_id.clone();
                        let prev_session_win = last_active_win.clone();
                        let target_win_ref = tool_win_trace.target_win.as_ref();
                        let hold_guard = Some((telemetry, pre_diff_hold_epoch));
                        if let Some(ref wid_hint) = overlap_target_wid {
                            let auto_som_overlap =
                                visual_noop_streak >= 2 || nearby_noop_streak >= 2;
                            let noop_streak_now = visual_noop_streak.max(nearby_noop_streak);
                            let followup_edge = resolve_adaptive_followup_edge(
                                env_followup_edge_override(),
                                cfg.visual_max_edge,
                                visual_only_window,
                                auto_som_overlap,
                                noop_streak_now,
                                caps.tight_vram_moe,
                                est_chars,
                            );
                            let want_preencode = caps.vision_preencode && !cancel.is_cancelled();
                            let diff_fut = attach_ui_diff_with_options(
                                backend,
                                &mut last_ctrl_map,
                                &mut last_active_win_id,
                                Some(&mut last_active_win),
                                target_win_ref,
                                &mut out_text,
                                baseline_fresh,
                                hold_guard,
                            );
                            let cap_fut = async {
                                let aw =
                                    resolve_window_arg(backend, Some(wid_hint.as_str())).await?;
                                let (decorated, gray_opt, ptr_marked, som_cands, canvas_box) =
                                    capture_and_process_window_with_som(
                                        backend,
                                        &aw,
                                        followup_edge,
                                        overlap_ptr_overlay.as_ref(),
                                        REANCHOR_WORK_WIDTH,
                                        auto_som_overlap,
                                    )
                                    .await?;
                                if want_preencode && !decorated.is_empty() {
                                    let kv_bg = kv.clone();
                                    let img_bg = decorated.clone();
                                    let cancel_bg = cancel.clone();
                                    tokio::spawn(async move {
                                        let _ = kv_bg.preencode_vision(&img_bg, cancel_bg).await;
                                    });
                                }
                                Some((aw, decorated, gray_opt, ptr_marked, som_cands, canvas_box))
                            };
                            let ((refreshed, queried), cap_res) = tokio::join!(diff_fut, cap_fut);
                            let post_diff_epoch = telemetry.soft_hold_epoch();
                            let hold_clean = !telemetry.is_soft_held()
                                && post_diff_epoch == pre_diff_hold_epoch;
                            ctrl_map_fresh = refreshed && hold_clean;
                            if ctrl_map_fresh {
                                ctrl_map_hold_epoch = post_diff_epoch;
                            }
                            ui_diff_queried_active = queried;
                            pre_captured_auto = cap_res;
                        } else {
                            let (refreshed, queried) = attach_ui_diff_with_options(
                                backend,
                                &mut last_ctrl_map,
                                &mut last_active_win_id,
                                Some(&mut last_active_win),
                                target_win_ref,
                                &mut out_text,
                                baseline_fresh,
                                hold_guard,
                            )
                            .await;
                            let post_diff_epoch = telemetry.soft_hold_epoch();
                            let hold_clean = !telemetry.is_soft_held()
                                && post_diff_epoch == pre_diff_hold_epoch;
                            ctrl_map_fresh = refreshed && hold_clean;
                            if ctrl_map_fresh {
                                ctrl_map_hold_epoch = post_diff_epoch;
                            }
                            ui_diff_queried_active = queried;
                        }
                        // Invalidate all window-scoped visual/crop/SoM caches whenever the active
                        // session window changed (including recycled window IDs or focusing the
                        // tool's own inactive target window) or focus departed the target.
                        let session_switched = window_identity_changed(
                            prev_session_win.as_ref(),
                            &prev_session_win_id,
                            last_active_win.as_ref(),
                            &last_active_win_id,
                        );
                        if session_switched {
                            last_visual = None;
                            last_visual_win = None;
                            last_region = None;
                            last_pointer = None;
                            just_zoomed_win = None;
                            last_som_candidates.clear();
                            last_som_win_id.clear();
                            last_som_win = None;
                            visual_only_window = false;
                            skip_uia_diff_canvas = false;
                            pre_captured_auto = None;
                        }
                    } else if is_action_tool {
                        ctrl_map_fresh = false;
                    }
                    if !ui_diff_queried_active {
                        // Even when UI diff did not run or could not query foreground (mid-batch
                        // action, failed submit after paste, screenshot focusing another window,
                        // minimize/close, or transient list_windows error), keep session window
                        // identity synced and drop stale caches immediately so subsequent calls
                        // never reuse the prior window's crop, SoM badges, visual frame, or UIA map.
                        if let Some(ref obs) = tool_win_trace.observed_active {
                            if !obs.id.is_empty()
                                && window_identity_changed(
                                    last_active_win.as_ref(),
                                    &last_active_win_id,
                                    Some(obs),
                                    &obs.id,
                                )
                            {
                                last_active_win_id = obs.id.clone();
                                last_active_win = Some(obs.clone());
                                last_ctrl_map.clear();
                                ctrl_map_fresh = false;
                                last_visual = None;
                                last_visual_win = None;
                                last_region = None;
                                last_pointer = None;
                                just_zoomed_win = None;
                                last_som_candidates.clear();
                                last_som_win_id.clear();
                                last_som_win = None;
                                visual_only_window = false;
                                skip_uia_diff_canvas = false;
                                pre_captured_auto = None;
                            }
                        } else if !is_err && is_closing_window_action {
                            // Minimizing or closing the current session window with no observed
                            // active fallback still invalidates prior window-scoped caches.
                            let closed_active = tool_win_trace.target_win.as_ref().is_none_or(|tw| {
                                !window_identity_changed(
                                    last_active_win.as_ref(),
                                    &last_active_win_id,
                                    Some(tw),
                                    &tw.id,
                                )
                            });
                            if closed_active {
                                last_active_win = None;
                                last_active_win_id.clear();
                                last_ctrl_map.clear();
                                ctrl_map_fresh = false;
                                last_visual = None;
                                last_visual_win = None;
                                last_region = None;
                                last_pointer = None;
                                just_zoomed_win = None;
                                last_som_candidates.clear();
                                last_som_win_id.clear();
                                last_som_win = None;
                                visual_only_window = false;
                                skip_uia_diff_canvas = false;
                                pre_captured_auto = None;
                            }
                        } else if (tool_win_trace.focus_requested && tc.name != "screenshot")
                            || partial_input_mutated
                            || (!is_err
                                && !is_closing_window_action
                                && matches!(
                                    tc.name.as_str(),
                                    "paste_text"
                                        | "send_keys"
                                        | "act_control"
                                        | "click_point"
                                        | "drag_point"
                                        | "draw_path"
                                        | "scroll"
                                        | "window_action"
                                ))
                        {
                            if let Some(ref tw) = tool_win_trace.target_win {
                                if !tw.id.is_empty()
                                    && window_identity_changed(
                                        last_active_win.as_ref(),
                                        &last_active_win_id,
                                        Some(tw),
                                        &tw.id,
                                    )
                                {
                                    if is_err {
                                        // OS focus moved away from the prior window, but final
                                        // foreground could not be observed; drop identity so the
                                        // next step rebuilds fresh state from live OS queries.
                                        last_active_win = None;
                                        last_active_win_id.clear();
                                    } else {
                                        last_active_win_id = tw.id.clone();
                                        last_active_win = Some(tw.clone());
                                    }
                                    last_ctrl_map.clear();
                                    ctrl_map_fresh = false;
                                    last_visual = None;
                                    last_visual_win = None;
                                    last_region = None;
                                    last_pointer = None;
                                    just_zoomed_win = None;
                                    last_som_candidates.clear();
                                    last_som_win_id.clear();
                                    last_som_win = None;
                                    visual_only_window = false;
                                    skip_uia_diff_canvas = false;
                                    pre_captured_auto = None;
                                }
                            }
                        } else if tc.name == "screenshot" && tool_win_trace.focus_requested {
                            // `screenshot` requested focus on another window, but foreground query
                            // was unavailable: drop cached window state instead of promoting B blindly.
                            last_active_win = None;
                            last_active_win_id.clear();
                            last_ctrl_map.clear();
                            ctrl_map_fresh = false;
                            last_visual = None;
                            last_visual_win = None;
                            last_region = None;
                            last_pointer = None;
                            just_zoomed_win = None;
                            last_som_candidates.clear();
                            last_som_win_id.clear();
                            last_som_win = None;
                            visual_only_window = false;
                            skip_uia_diff_canvas = false;
                            pre_captured_auto = None;
                        }
                    }
                    // Always drop stale visual/crop/SoM state after `paste_text` causes a window
                    // switch or same-window navigation (including mid-batch `paste_text(submit=true)`
                    // where UI diff did not run).
                    if tc.name == "paste_text" {
                        if let Ok(v) = serde_json::from_str::<Value>(&out_text) {
                            let switched = v
                                .get("active_window_changed")
                                .and_then(|x| x.as_bool())
                                == Some(true);
                            let navigated =
                                v.get("title_changed").and_then(|x| x.as_bool()) == Some(true);
                            if switched || navigated {
                                if !ui_diff_queried_active {
                                    last_ctrl_map.clear();
                                    ctrl_map_fresh = false;
                                }
                                last_visual = None;
                                last_visual_win = None;
                                last_region = None;
                                last_pointer = None;
                                just_zoomed_win = None;
                                last_som_candidates.clear();
                                last_som_win_id.clear();
                                last_som_win = None;
                                if switched {
                                    visual_only_window = false;
                                    skip_uia_diff_canvas = false;
                                }
                                pre_captured_auto = None;
                            }
                        }
                    }
                    let mut img_opt = img_opt;
                    let mut full_window_meta: Option<(WindowInfo, (i32, i32), Instant)> = None;
                    let mut img_caption =
                        "Here is the captured screenshot from the tool call above.".to_string();
                    if tc.name == "screenshot" && !is_err {
                        let shot_focus_failed = serde_json::from_str::<Value>(&out_text)
                            .ok()
                            .and_then(|v| v.get("focus_activated").and_then(|x| x.as_bool()))
                            == Some(false);
                        if !shot_focus_failed {
                            took_screenshot_this_turn = true;
                            last_missing_crop_pt = None;
                        }
                        screenshot_seq += 1;
                        if let Some(raw_img) = img_opt.take() {
                            if shot_focus_failed {
                                // Target window failed to activate before capture; do NOT
                                // populate `last_visual`/`last_region`/SoM/`full_window_meta`
                                // from potentially overlapping foreground window pixels.
                                img_caption = "[SCREENSHOT WARNING: target window failed to activate before capture; image may show another overlapping window — verify active window before clicking]".to_string();
                                img_opt = Some(raw_img);
                            } else if let Ok(mut parsed) = serde_json::from_str::<Value>(&out_text)
                            {
                                let region_opt = parsed
                                    .get("region")
                                    .and_then(|r| r.as_array())
                                    .filter(|a| a.len() == 4)
                                    .and_then(|a| {
                                        Some([
                                            a[0].as_i64()? as i32,
                                            a[1].as_i64()? as i32,
                                            a[2].as_i64()? as i32,
                                            a[3].as_i64()? as i32,
                                        ])
                                    });
                                if let Some(reg) = region_opt {
                                    let reg_wid = parsed
                                        .get("window_id")
                                        .and_then(|s| s.as_str())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("")
                                        .to_string();
                                    last_region = Some((
                                        tool_win_trace.target_win.clone(),
                                        reg_wid.clone(),
                                        reg,
                                    ));
                                    if !reg_wid.is_empty() {
                                        just_zoomed_win = Some((reg_wid, Instant::now()));
                                    }
                                    let decorated = annotate_region_ruler_0_to_1000(&raw_img, reg);
                                    img_caption = format!(
                                        "[LIVE HD REGION ZOOM #{} covering global window X={}..{}, Y={}..{} — read 0..1000 coordinates directly off the bold 4-edge rulers of THIS image ONLY]",
                                        screenshot_seq, reg[0], reg[2], reg[1], reg[3]
                                    );
                                    img_opt = Some(decorated);
                                } else if let Some(wid) = parsed
                                    .get("window_id")
                                    .and_then(|s| s.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(|s| s.to_string())
                                {
                                    just_zoomed_win = None;
                                    let ptr_overlay = last_pointer
                                        .as_ref()
                                        .filter(|(pw, _, ts)| {
                                            *pw == wid && ts.elapsed() <= Duration::from_secs(15)
                                        })
                                        .map(|(_, ov, _)| ov);
                                    let want_som = serde_json::from_str::<Value>(&tc.arguments)
                                        .ok()
                                        .and_then(|a| {
                                            a.get("annotate_candidates")
                                                .and_then(|v| v.as_bool())
                                        })
                                        .unwrap_or(false)
                                        || (visual_only_window
                                            && (visual_noop_streak >= 2
                                                || nearby_noop_streak >= 2));
                                    let (decorated, gray_opt, ptr_marked, som_cands, canvas_box) =
                                        process_window_screenshot_with_som(
                                            &raw_img,
                                            ptr_overlay,
                                            REANCHOR_WORK_WIDTH,
                                            want_som,
                                        );
                                    if let Some((w, h, gray)) = gray_opt {
                                        let win_sz =
                                            window_size_from_receipt_or_gray(Some(&parsed), w, h);
                                        latest_state_digest = CompactGrayGrid::from_gray(
                                            wid.clone(),
                                            win_sz,
                                            screenshot_seq,
                                            w,
                                            h,
                                            &gray,
                                        );
                                        last_visual = Some(LastVisualFrame {
                                            window_id: wid.clone(),
                                            width: w,
                                            height: h,
                                            gray,
                                            captured_at: Instant::now(),
                                        });
                                        last_visual_win = tool_win_trace.target_win.clone();
                                    }
                                    let mut parsed_dirty = false;
                                    if ptr_marked {
                                        if let Some(ov) = ptr_overlay {
                                            parsed["last_pointer_marked"] = ov.to_receipt_json();
                                            parsed_dirty = true;
                                        }
                                    }
                                    if let Some(cb) = canvas_box {
                                        parsed["canvas_box"] = json!(cb);
                                        parsed["canvas_center"] =
                                            json!([(cb[0] + cb[2]) / 2, (cb[1] + cb[3]) / 2]);
                                        parsed_dirty = true;
                                    }
                                    if parsed_dirty {
                                        out_text = parsed.to_string();
                                    }
                                    last_som_candidates = som_cands;
                                    last_som_win_id = wid.clone();
                                    last_som_win = tool_win_trace.target_win.clone();
                                    last_region = None;
                                    let som_line = format_som_table(&last_som_candidates);
                                    img_caption = if som_line.is_empty() {
                                        format!(
                                            "[LIVE SCREENSHOT #{} — current window state; read normalized 0..1000 coordinates directly off the 100..900 border rulers (red dashed lines = 500,500; NEVER raw pixels) of THIS image ONLY]",
                                            screenshot_seq
                                        )
                                    } else {
                                        format!(
                                            "[LIVE SCREENSHOT #{} — current window state with numbered Set-of-Mark badges (#1..#24)]\n{}",
                                            screenshot_seq, som_line
                                        )
                                    };
                                    if caps.vision_preencode && !cancel.is_cancelled() {
                                        let kv_bg = kv.clone();
                                        let img_bg = decorated.clone();
                                        let cancel_bg = cancel.clone();
                                        tokio::spawn(async move {
                                            let _ = kv_bg.preencode_vision(&img_bg, cancel_bg).await;
                                        });
                                    }
                                    if !decorated.is_empty() {
                                        if let Some(cw) = captured_window.take() {
                                            if let Some(win_size) = window_bounds_size(&cw) {
                                                full_window_meta =
                                                    Some((cw, win_size, Instant::now()));
                                            }
                                        }
                                    }
                                    img_opt = Some(decorated);
                                } else {
                                    last_region = None;
                                    img_opt = Some(raw_img);
                                }
                            } else {
                                img_opt = Some(raw_img);
                            }
                        }
                    } else if tc.name == "zoom_region" && !is_err {
                        took_screenshot_this_turn = true;
                        last_missing_crop_pt = None;
                        if let Ok(v) = serde_json::from_str::<Value>(&out_text) {
                            if let Some(wid) = v
                                .get("window_id")
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                just_zoomed_win = Some((wid.to_string(), Instant::now()));
                            }
                        }
                    } else if matches!(
                        tc.name.as_str(),
                        "click_point" | "drag_point" | "draw_path" | "scroll" | "send_keys"
                    ) && !is_err
                    {
                        if let Ok(mut v) = serde_json::from_str::<Value>(&out_text) {
                            let clicked_wid =
                                v.get("window_id").and_then(|x| x.as_str()).unwrap_or("");
                            let active_wid = v
                                .get("active_window_id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("");
                            let active_wid_changed = v
                                .get("active_window_changed")
                                .and_then(|x| x.as_bool())
                                == Some(true)
                                || (!active_wid.is_empty()
                                    && !clicked_wid.is_empty()
                                    && active_wid != clicked_wid);
                            let title_changed_now =
                                v.get("title_changed").and_then(|x| x.as_bool()) == Some(true);
                            let in_window_nav = title_changed_now && !active_wid_changed;
                            let switched_away = active_wid_changed;
                            if switched_away {
                                last_visual = None;
                                last_visual_win = None;
                                prior_shot = None;
                                latest_turn_shot = None;
                                latest_state_digest = None;
                                last_pointer = None;
                                last_region = None;
                                just_zoomed_win = None;
                                last_som_candidates.clear();
                                last_som_win_id.clear();
                                last_som_win = None;
                                visual_only_window = false;
                                skip_uia_diff_canvas = false;
                            } else if in_window_nav {
                                // Same window navigated to another tab/page: drop stale pixel frame
                                // and crosshair from the previous tab, while preserving
                                // `visual_only_window` when `last_ctrl_map` is empty (0-UIA window)
                                // so post-navigation auto-screenshots remain enabled.
                                if last_ctrl_map.is_empty() {
                                    if last_visual.is_some() {
                                        visual_only_window = true;
                                    }
                                } else {
                                    visual_only_window = false;
                                    skip_uia_diff_canvas = false;
                                }
                                if !ui_diff_queried_active {
                                    last_ctrl_map.clear();
                                    ctrl_map_fresh = false;
                                }
                                last_visual = None;
                                last_visual_win = None;
                                last_pointer = None;
                                last_region = None;
                                just_zoomed_win = None;
                                last_som_candidates.clear();
                                last_som_win_id.clear();
                                last_som_win = None;
                            } else if let Some(ov) = PointerOverlay::from_tool_receipt(&tc.name, &v)
                            {
                                if let Some(wid) = v
                                    .get("active_window_id")
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        v.get("window_id")
                                            .and_then(|x| x.as_str())
                                            .filter(|s| !s.is_empty())
                                    })
                                {
                                    last_pointer = Some((wid.to_string(), ov, Instant::now()));
                                }
                            }
                            // Auto-attach a fresh post-action screenshot on visual actions once
                            // in visual mode (including non-modifier `send_keys` on visual/canvas
                            // surfaces where UIA exposes no state change), saving an extra
                            // `screenshot()` LLM roundtrip on every visual step.
                            let cancelled_gate = v
                                .get("cancelled_by_user")
                                .and_then(|x| x.as_bool())
                                .unwrap_or(false);
                            let is_hover = v
                                .get("button")
                                .and_then(|x| x.as_str())
                                .is_some_and(|b| b.eq_ignore_ascii_case("hover"));
                            let is_zero_uia_tab_nav = tc.name == "send_keys"
                                && v.get("tab_nav_shortcut").and_then(|x| x.as_bool())
                                    == Some(true)
                                && (visual_only_window || last_ctrl_map.is_empty());
                            let send_keys_allows_auto = if tc.name == "send_keys" {
                                let has_mod = v
                                    .get("has_modifier")
                                    .and_then(|x| x.as_bool())
                                    .unwrap_or(false);
                                let is_canvas_edit = v
                                    .get("canvas_edit_shortcut")
                                    .and_then(|x| x.as_bool())
                                    .unwrap_or(false);
                                // Ignore non-editable outer window-frame banners
                                // (e.g. info-bar popups); only skip auto-screenshot when an
                                // accessible control took focus or edited its value.
                                let has_editable_ui_diff = v
                                    .get("focused_control")
                                    .and_then(|x| x.as_str())
                                    .is_some_and(|s| !s.is_empty())
                                    || v.get("ui_changed")
                                        .and_then(|x| x.as_array())
                                        .is_some_and(|a| {
                                            a.iter().any(|item| {
                                                item.as_str()
                                                    .is_some_and(|s| s.contains("value="))
                                            })
                                        });
                                ((!has_mod || is_canvas_edit)
                                    && (visual_only_window
                                        || (last_visual.is_some() && !has_editable_ui_diff)))
                                    || is_zero_uia_tab_nav
                            } else {
                                true
                            };
                            let click_focused_native_input = tc.name == "click_point"
                                && !visual_only_window
                                && !last_ctrl_map.is_empty()
                                && v.get("visual_changed").and_then(|x| x.as_bool()) != Some(false)
                                && v.get("focused_control")
                                    .and_then(|x| x.as_str())
                                    .is_some_and(|fc| {
                                        fc.contains("] Edit ") || fc.contains("] ComboBox ")
                                    });
                            let force_canvas_auto_shot =
                                matches!(tc.name.as_str(), "draw_path" | "drag_point")
                                    || is_zero_uia_tab_nav;
                            if is_last_in_batch
                                && include_vision
                                && img_opt.is_none()
                                && (pending_images.is_empty() || force_canvas_auto_shot)
                                && (took_screenshot_this_turn || force_canvas_auto_shot)
                                && !cancelled_gate
                                && !is_hover
                                && !switched_away
                                && !click_focused_native_input
                                && send_keys_allows_auto
                                && (visual_only_window
                                    || last_visual.is_some()
                                    || force_canvas_auto_shot)
                            {
                                let target_wid = if !active_wid.is_empty() {
                                    Some(active_wid)
                                } else if !clicked_wid.is_empty() {
                                    Some(clicked_wid)
                                } else {
                                    None
                                };
                                let auto_som = visual_noop_streak >= 2 || nearby_noop_streak >= 2;
                                let prepared_auto = if let Some(pre) =
                                    pre_captured_auto.take().filter(|(aw, _, _, _, _, _)| {
                                        target_wid.is_none_or(|tw| aw.id == tw)
                                    })
                                {
                                    Some(pre)
                                } else if let Some(aw) =
                                    resolve_window_arg(backend, target_wid).await
                                {
                                    // Adaptive visual resolution: explicit `screenshot()` stays at
                                    // full `visual_max_edge` (1280px), while rapid follow-up frames
                                    // scale down to 768px on hybrid UIA+visual windows or tight-VRAM
                                    // MoE endpoints (cutting ViT + prefill tokens by ~44%) and 896px
                                    // on pure-visual surfaces, boosting back to 1024px on any miss.
                                    let noop_streak_now = visual_noop_streak.max(nearby_noop_streak);
                                    let followup_edge = resolve_adaptive_followup_edge(
                                        env_followup_edge_override(),
                                        cfg.visual_max_edge,
                                        visual_only_window,
                                        auto_som,
                                        noop_streak_now,
                                        caps.tight_vram_moe,
                                        est_chars,
                                    );
                                    let ptr_overlay_now = if matches!(
                                        tc.name.as_str(),
                                        "click_point" | "drag_point" | "draw_path"
                                    ) {
                                        last_pointer
                                            .as_ref()
                                            .filter(|(pw, _, ts)| {
                                                *pw == aw.id
                                                    && ts.elapsed() <= Duration::from_secs(15)
                                            })
                                            .map(|(_, ov, _)| ov)
                                    } else {
                                        None
                                    };
                                    capture_and_process_window_with_som(
                                        backend,
                                        &aw,
                                        followup_edge,
                                        ptr_overlay_now,
                                        REANCHOR_WORK_WIDTH,
                                        auto_som,
                                    )
                                    .await
                                    .map(
                                        |(
                                            decorated,
                                            gray_opt,
                                            ptr_marked,
                                            som_cands,
                                            canvas_box,
                                        )| {
                                            if caps.vision_preencode && !cancel.is_cancelled() {
                                                let kv_bg = kv.clone();
                                                let img_bg = decorated.clone();
                                                let cancel_bg = cancel.clone();
                                                tokio::spawn(async move {
                                                    let _ = kv_bg
                                                        .preencode_vision(&img_bg, cancel_bg)
                                                        .await;
                                                });
                                            }
                                            (
                                                aw, decorated, gray_opt, ptr_marked, som_cands,
                                                canvas_box,
                                            )
                                        },
                                    )
                                } else {
                                    None
                                };
                                if let Some((
                                    aw,
                                    decorated,
                                    gray_opt,
                                    ptr_marked,
                                    som_cands,
                                    canvas_box,
                                )) = prepared_auto
                                {
                                    {
                                        if !decorated.is_empty() {
                                            took_screenshot_this_turn = true;
                                            screenshot_seq += 1;
                                            just_zoomed_win = None;
                                            last_region = None;
                                            let ptr_overlay = if matches!(
                                                tc.name.as_str(),
                                                "click_point" | "drag_point" | "draw_path"
                                            ) {
                                                last_pointer
                                                    .as_ref()
                                                    .filter(|(pw, _, ts)| {
                                                        *pw == aw.id
                                                            && ts.elapsed()
                                                                <= Duration::from_secs(15)
                                                    })
                                                    .map(|(_, ov, _)| ov)
                                            } else {
                                                None
                                            };
                                            let ptr_xy =
                                                ptr_overlay.and_then(|ov| ov.primary_point());
                                            if auto_som {
                                                last_som_candidates = som_cands;
                                                last_som_win_id = aw.id.clone();
                                                last_som_win = Some(aw.clone());
                                            } else {
                                                last_som_candidates.clear();
                                                last_som_win_id.clear();
                                                last_som_win = None;
                                            }
                                            if let Some((w, h, gray)) = gray_opt {
                                                if tc.name == "send_keys"
                                                    && v.get("clear_ignored_by_canvas")
                                                        .and_then(|x| x.as_bool())
                                                        != Some(true)
                                                {
                                                    let vis_changed = last_visual
                                                        .as_ref()
                                                        .filter(|prev| prev.window_id == aw.id)
                                                        .map(|prev| {
                                                            reanchor::frame_visual_diff_mad(
                                                                prev, &gray, w, h,
                                                            ) >= 0.35
                                                        })
                                                        .unwrap_or(true);
                                                    v["visual_changed"] = json!(vis_changed);
                                                } else if tc.name == "click_point"
                                                    && v.get("visual_changed")
                                                        .and_then(|x| x.as_bool())
                                                        == Some(true)
                                                    && v.get("active_window_changed")
                                                        .and_then(|x| x.as_bool())
                                                        != Some(true)
                                                    && v.get("title_changed")
                                                        .and_then(|x| x.as_bool())
                                                        != Some(true)
                                                    && v.get("typed_ok")
                                                        .and_then(|x| x.as_bool())
                                                        != Some(true)
                                                    && !v
                                                        .get("verify")
                                                        .and_then(|x| x.as_str())
                                                        .is_some_and(|s| {
                                                            s.starts_with("confirmed/clipboard")
                                                        })
                                                    && v.get("ui_added")
                                                        .and_then(|x| x.as_array())
                                                        .is_none_or(|a| a.is_empty())
                                                    && v.get("ui_changed")
                                                        .and_then(|x| x.as_array())
                                                        .is_none_or(|a| a.is_empty())
                                                {
                                                    let cur_clicked_ctrl = v
                                                        .get("clicked_control")
                                                        .and_then(|x| x.as_str())
                                                        .map(str::trim)
                                                        .filter(|s| !s.is_empty());
                                                    let ctrl_state_transition =
                                                        clicked_control_state_changed(
                                                            last_clicked_control.as_deref(),
                                                            cur_clicked_ctrl,
                                                        );
                                                    if !ctrl_state_transition {
                                                        if let Some(prev) = last_visual
                                                            .as_ref()
                                                            .filter(|prev| prev.window_id == aw.id)
                                                        {
                                                            let frame_mad =
                                                                reanchor::frame_visual_diff_mad(
                                                                    prev, &gray, w, h,
                                                                );
                                                            let settled_roi_mad = ptr_xy
                                                                .map(|(lx, ly)| {
                                                                    reanchor::roi_visual_diff_mad(
                                                                        prev, &gray, w, h, lx, ly,
                                                                    )
                                                                })
                                                                .unwrap_or(0.0);
                                                            let small_persistent_edit = if w
                                                                == prev.width
                                                                && h == prev.height
                                                            {
                                                                reanchor::detect_drag_visual_change(
                                                                    w, h, &prev.gray, &gray,
                                                                )
                                                                .0
                                                            } else {
                                                                reanchor::resize_gray_if_needed(
                                                                    gray.clone(),
                                                                    w,
                                                                    h,
                                                                    prev.width,
                                                                    prev.height,
                                                                )
                                                                .map(|aligned| {
                                                                    reanchor::detect_drag_visual_change(
                                                                        prev.width,
                                                                        prev.height,
                                                                        &prev.gray,
                                                                        &aligned,
                                                                    )
                                                                    .0
                                                                })
                                                                .unwrap_or(false)
                                                            };
                                                            if frame_mad < 0.35
                                                                && settled_roi_mad < 1.5
                                                                && !small_persistent_edit
                                                            {
                                                                tracing::info!(
                                                                    "click_point settled-frame denoising: downgrading false visual_changed (frame_mad={:.3}, roi_mad={:.3})",
                                                                    frame_mad,
                                                                    settled_roi_mad
                                                                );
                                                                v["visual_changed"] = json!(false);
                                                                v["screen_changed"] = json!(false);
                                                                v["verify"] = json!(
                                                                    "unchanged/settled_frame"
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                                let win_sz =
                                                    window_size_from_info_or_gray(&aw, w, h);
                                                latest_state_digest = CompactGrayGrid::from_gray(
                                                    aw.id.clone(),
                                                    win_sz,
                                                    screenshot_seq,
                                                    w,
                                                    h,
                                                    &gray,
                                                );
                                                last_visual = Some(LastVisualFrame {
                                                    window_id: aw.id.clone(),
                                                    width: w,
                                                    height: h,
                                                    gray,
                                                    captured_at: Instant::now(),
                                                });
                                                last_visual_win = Some(aw.clone());
                                            }
                                            v["auto_screenshot"] = json!(true);
                                            if let Some(cb) = canvas_box {
                                                v["canvas_box"] = json!(cb);
                                                v["canvas_center"] = json!([
                                                    (cb[0] + cb[2]) / 2,
                                                    (cb[1] + cb[3]) / 2
                                                ]);
                                            }
                                            if ptr_marked {
                                                if let Some(ov) = ptr_overlay {
                                                    v["last_pointer_marked"] =
                                                        ov.to_receipt_json();
                                                }
                                            }
                                            out_text = v.to_string();
                                            let som_line = if auto_som {
                                                format_som_table(&last_som_candidates)
                                            } else {
                                                String::new()
                                            };
                                            let marker_note = if ptr_marked
                                                && ptr_overlay.is_some_and(|ov| ov.is_trajectory())
                                            {
                                                "; green ring = drag/stroke start, red crosshair = end — adjust coordinates directly if offset from target"
                                            } else {
                                                ""
                                            };
                                            img_caption = if som_line.is_empty() {
                                                format!(
                                                    "[LIVE SCREENSHOT #{} — UPDATED post-action view; read normalized 0..1000 coordinates directly off the 100..900 border rulers (red dashed lines = 500,500; NEVER raw pixels) of THIS image ONLY{} and proceed directly without calling screenshot() again]",
                                                    screenshot_seq, marker_note
                                                )
                                            } else {
                                                format!(
                                                    "[LIVE SCREENSHOT #{} — UPDATED post-action view with Set-of-Mark candidate badges; read normalized 0..1000 coordinates off the 100..900 border rulers (NEVER raw pixels), pick a badge `candidate_id` or exact (x,y), or dismiss any obstructing popup first{}]\n{}",
                                                    screenshot_seq, marker_note, som_line
                                                )
                                            };
                                            if !aw.min && !aw.is_self_window() {
                                                if let Some(win_size) = window_bounds_size(&aw) {
                                                    full_window_meta = Some((
                                                        aw.clone(),
                                                        win_size,
                                                        Instant::now(),
                                                    ));
                                                }
                                            }
                                            img_opt = Some(decorated);
                                        }
                                    }
                                }
                            }
                        }
                    } else if tc.name == "act_control"
                        && !is_err
                        && is_last_in_batch
                        && include_vision
                        && img_opt.is_none()
                        && pending_images.is_empty()
                        && took_screenshot_this_turn
                        && visual_mutations > 0
                    {
                        // When a visual-editing turn confirms/closes a modal/tool dialog via
                        // `act_control` (e.g. clicking OK/Apply), automatically attach one fresh
                        // screenshot of the returned main canvas so the model inspects the actual
                        // rendered visual effect before declaring completion.
                        if let Ok(mut v) = serde_json::from_str::<Value>(&out_text) {
                            let cancelled_gate = v
                                .get("cancelled_by_user")
                                .and_then(|x| x.as_bool())
                                .unwrap_or(false);
                            let dialog_transition = v
                                .get("active_window_changed")
                                .and_then(|x| x.as_bool())
                                == Some(true)
                                || v.get("title_changed").and_then(|x| x.as_bool()) == Some(true);
                            let commit_click = serde_json::from_str::<Value>(&tc.arguments)
                                .ok()
                                .is_some_and(|a| {
                                    final_verify::is_commit_tool_call(
                                        "act_control",
                                        &a,
                                        &last_ctrl_map,
                                    )
                                });
                            if !cancelled_gate && (dialog_transition || commit_click) {
                                let target_wid = v
                                    .get("active_window_id")
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        v.get("window_id")
                                            .and_then(|x| x.as_str())
                                            .filter(|s| !s.is_empty())
                                    });
                                if let Some(aw) = resolve_window_arg(backend, target_wid).await {
                                    let followup_edge = resolve_adaptive_followup_edge(
                                        env_followup_edge_override(),
                                        cfg.visual_max_edge,
                                        visual_only_window,
                                        false,
                                        0,
                                        caps.tight_vram_moe,
                                        est_chars,
                                    );
                                    if let Some((decorated, gray_opt, _, _, canvas_box)) =
                                        capture_and_process_window_with_som(
                                            backend,
                                            &aw,
                                            followup_edge,
                                            None,
                                            REANCHOR_WORK_WIDTH,
                                            false,
                                        )
                                        .await
                                    {
                                        {
                                            if !decorated.is_empty() {
                                                screenshot_seq += 1;
                                                last_region = None;
                                                if caps.vision_preencode && !cancel.is_cancelled() {
                                                    let kv_bg = kv.clone();
                                                    let img_bg = decorated.clone();
                                                    let cancel_bg = cancel.clone();
                                                    tokio::spawn(async move {
                                                        let _ = kv_bg
                                                            .preencode_vision(&img_bg, cancel_bg)
                                                            .await;
                                                    });
                                                }
                                                if let Some((w, h, gray)) = gray_opt {
                                                    let win_sz =
                                                        window_size_from_info_or_gray(&aw, w, h);
                                                    latest_state_digest =
                                                        CompactGrayGrid::from_gray(
                                                            aw.id.clone(),
                                                            win_sz,
                                                            screenshot_seq,
                                                            w,
                                                            h,
                                                            &gray,
                                                        );
                                                    last_visual = Some(LastVisualFrame {
                                                        window_id: aw.id.clone(),
                                                        width: w,
                                                        height: h,
                                                        gray,
                                                        captured_at: Instant::now(),
                                                    });
                                                    last_visual_win = Some(aw.clone());
                                                }
                                                v["auto_screenshot"] = json!(true);
                                                if let Some(cb) = canvas_box {
                                                    v["canvas_box"] = json!(cb);
                                                    v["canvas_center"] = json!([
                                                        (cb[0] + cb[2]) / 2,
                                                        (cb[1] + cb[3]) / 2
                                                    ]);
                                                }
                                                out_text = v.to_string();
                                                img_caption = format!(
                                                    "[LIVE SCREENSHOT #{} — UPDATED post-dialog view; visually verify whether the edit actually took effect on the canvas before replying]",
                                                    screenshot_seq
                                                );
                                                if !aw.min && !aw.is_self_window() {
                                                    if let Some(win_size) = window_bounds_size(&aw)
                                                    {
                                                        full_window_meta = Some((
                                                            aw.clone(),
                                                            win_size,
                                                            Instant::now(),
                                                        ));
                                                    }
                                                }
                                                img_opt = Some(decorated);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    tracing::info!(
                        "agent tool result: {} ({}ms) err={} out={}",
                        tc.name,
                        tool_ms,
                        is_err,
                        out_text.chars().take(600).collect::<String>()
                    );
                    let parsed_receipt = launch_parsed_receipt
                        .take()
                        .or_else(|| serde_json::from_str::<Value>(&out_text).ok());
                    if tc.name == "paste_text" {
                        if let Ok(a) = serde_json::from_str::<Value>(&tc.arguments) {
                            let resolved_wid = parsed_receipt
                                .as_ref()
                                .and_then(|v| v.get("window_id"))
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&last_active_win_id);
                            sig = canonical_paste_sig(&a, resolved_wid);
                        }
                    }
                    let focused_now = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("focused_control"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let focused_changed =
                        !focused_now.is_empty() && focused_now != last_focused_ctrl;
                    if !focused_now.is_empty() {
                        last_focused_ctrl = focused_now.to_string();
                    }
                    let is_mutating_gui = matches!(
                        tc.name.as_str(),
                        "click_point"
                            | "drag_point"
                            | "draw_path"
                            | "act_control"
                            | "send_keys"
                            | "paste_text"
                            | "scroll"
                    );
                    let draw_verify_str = if tc.name == "draw_path" {
                        parsed_receipt
                            .as_ref()
                            .and_then(|v| v.get("verify"))
                            .and_then(|x| x.as_str())
                    } else {
                        None
                    };
                    let draw_verify_uncertain =
                        draw_verify_str.is_some_and(|s| s.starts_with("uncertain/"));
                    let draw_verify_unchanged = draw_verify_str == Some("unchanged/draw_visual");
                    let explicit_visual_unchanged = !draw_verify_uncertain
                        && matches!(
                            tc.name.as_str(),
                            "click_point" | "drag_point" | "draw_path"
                        )
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("visual_changed").and_then(|x| x.as_bool()) == Some(false)
                                && v.get("screen_changed").and_then(|x| x.as_bool()) == Some(false)
                                && v.get("title_changed").and_then(|x| x.as_bool()) != Some(true)
                                && v.get("active_window_changed").and_then(|x| x.as_bool())
                                    != Some(true)
                        });
                    let paste_explicitly_unverified = tc.name == "paste_text"
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("effect_verified").and_then(|x| x.as_bool()) == Some(false)
                        });
                    let ui_diff_changed = parsed_receipt.as_ref().is_some_and(|v| {
                        v.get("ui_added")
                            .and_then(|x| x.as_array())
                            .is_some_and(|a| !a.is_empty())
                            || v.get("ui_changed")
                                .and_then(|x| x.as_array())
                                .is_some_and(|a| !a.is_empty())
                    });
                    let non_focus_change = if explicit_visual_unchanged {
                        false
                    } else {
                        parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("title_changed").and_then(|x| x.as_bool()) == Some(true)
                                || v.get("active_window_changed").and_then(|x| x.as_bool())
                                    == Some(true)
                                || v.get("visual_changed").and_then(|x| x.as_bool()) == Some(true)
                                || v.get("screen_changed").and_then(|x| x.as_bool()) == Some(true)
                                || (!paste_explicitly_unverified && ui_diff_changed)
                        })
                    };
                    // Focusing a different native input field inside a dialog moves only a 1px
                    // caret (often below whole-window MAD threshold), so never let whole-window
                    // `explicit_visual_unchanged` override a verified OS focus or UIA diff change
                    // on `click_point`.
                    let click_focus_or_ui_changed =
                        tc.name == "click_point" && (focused_changed || ui_diff_changed);
                    let had_change = if is_mutating_gui && !is_err {
                        if paste_explicitly_unverified {
                            false
                        } else if explicit_visual_unchanged {
                            click_focus_or_ui_changed
                        } else {
                            focused_changed || non_focus_change
                        }
                    } else {
                        false
                    };
                    // Distinguish genuinely unmeasured successful `paste_text` dispatches
                    // (`visual_changed: null`) from confirmed no-change so filling multiple
                    // distinct fields doesn't trip `same_out_streak` / `total_no_change_streak`,
                    // while still catching identical repeated pastes (`sig == last_sig`) and
                    // confirmed `visual_changed: false` no-ops.
                    let is_same_sig_as_prev = sig == last_sig;
                    let unmeasured_distinct_paste = tc.name == "paste_text"
                        && !is_err
                        && !is_same_sig_as_prev
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("input_dispatched").and_then(|x| x.as_bool()) == Some(true)
                                && v.get("visual_changed").is_some_and(Value::is_null)
                                && v.get("effect_verified").and_then(|x| x.as_bool()) != Some(true)
                        });
                    let unmeasured_intermediate_click = tc.name == "click_point"
                        && !is_err
                        && !is_same_sig_as_prev
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("visual_changed").is_some_and(Value::is_null)
                                && v.get("screen_changed").and_then(|x| x.as_bool()) != Some(true)
                        });
                    // Detect repeated Tab/focus-cycling loops where the exact same `send_keys`
                    // wraps `focused_control` back onto an already-visited control with zero
                    // content/visual progress.
                    if tc.name == "send_keys" && !is_err && focused_changed && !non_focus_change {
                        if sig != focus_cycle_sig {
                            focus_cycle_sig = sig.clone();
                            focus_cycle_seen.clear();
                            focus_cycle_wraps = 0;
                            focus_cycle_nudged = false;
                        }
                        if focus_cycle_seen.iter().any(|s| s == focused_now) {
                            focus_cycle_wraps += 1;
                            focus_cycle_seen.clear();
                        }
                        focus_cycle_seen.push(focused_now.to_string());
                    } else if is_action_tool {
                        focus_cycle_sig.clear();
                        focus_cycle_seen.clear();
                        focus_cycle_wraps = 0;
                        focus_cycle_nudged = false;
                    }
                    if is_mutating_gui {
                        if had_change || unmeasured_distinct_paste {
                            no_change_streak = 0;
                            total_no_change_streak = 0;
                            total_no_change_nudged = false;
                        } else if !draw_verify_uncertain && !unmeasured_intermediate_click {
                            no_change_streak += 1;
                            total_no_change_streak += 1;
                        }
                    }
                    if !is_err && draw_verify_unchanged {
                        draw_unchanged_in_batch = true;
                    }
                    let parsed_visual_noop =
                        matches!(tc.name.as_str(), "click_point" | "drag_point" | "draw_path")
                            && !is_err
                            && !had_change
                            && !draw_verify_uncertain
                            && parsed_receipt.as_ref().is_none_or(|v| {
                                !v.get("visual_changed").is_some_and(Value::is_null)
                            });
                    if parsed_visual_noop {
                        if sig == last_visual_action_sig {
                            visual_noop_streak += 1;
                        } else {
                            last_visual_action_sig = sig.clone();
                            visual_noop_streak = 1;
                            visual_noop_nudged = false;
                        }
                        if matches!(tc.name.as_str(), "click_point" | "drag_point") {
                            let req_pt = serde_json::from_str::<Value>(&tc.arguments)
                                .ok()
                                .and_then(|a| {
                                    if tc.name == "drag_point" {
                                        Some((
                                            a.get("from_x")?.as_i64()? as i32,
                                            a.get("from_y")?.as_i64()? as i32,
                                        ))
                                    } else {
                                        Some((
                                            a.get("x")?.as_i64()? as i32,
                                            a.get("y")?.as_i64()? as i32,
                                        ))
                                    }
                                });
                            let clicked_pt = parsed_receipt
                                .as_ref()
                                .and_then(|v| {
                                    if tc.name == "drag_point" {
                                        v.get("from")
                                    } else {
                                        v.get("clicked")
                                    }
                                })
                                .and_then(|c| c.as_array())
                                .and_then(|a| {
                                    Some((a.first()?.as_i64()? as i32, a.get(1)?.as_i64()? as i32))
                                });
                            let near_clicked = clicked_pt.is_some_and(|(cx, cy)| {
                                last_noop_click_pt.is_some_and(|(lx, ly)| {
                                    (cx - lx).abs() <= 45 && (cy - ly).abs() <= 45
                                })
                            });
                            let near_req = req_pt.is_some_and(|(rx, ry)| {
                                last_noop_req_pt.is_some_and(|(lx, ly)| {
                                    (rx - lx).abs() <= 45 && (ry - ly).abs() <= 45
                                })
                            });
                            if near_clicked || near_req {
                                nearby_noop_streak += 1;
                                last_noop_was_drag = tc.name == "drag_point";
                            } else if clicked_pt.is_some() || req_pt.is_some() {
                                last_noop_click_pt = clicked_pt;
                                last_noop_req_pt = req_pt;
                                last_noop_was_drag = tc.name == "drag_point";
                                nearby_noop_streak = 1;
                                nearby_noop_nudged = false;
                            }
                        }
                    } else if is_action_tool {
                        last_visual_action_sig.clear();
                        visual_noop_streak = 0;
                        visual_noop_nudged = false;
                        last_noop_click_pt = None;
                        last_noop_req_pt = None;
                        last_noop_was_drag = false;
                        nearby_noop_streak = 0;
                        nearby_noop_nudged = false;
                    }
                    let parsed_args = serde_json::from_str::<Value>(&tc.arguments).ok();
                    let mut inspect_cycle_sig_override: Option<String> = None;
                    let mut inspect_out_wid: Option<String> = None;
                    let mut inspect_obs_changed = false;
                    if tc.name == "inspect_window" && !is_err {
                        let out_wid = inspect_window_output_wid(&out_text);
                        if !out_wid.is_empty() {
                            inspect_out_wid = Some(out_wid.to_string());
                            if let Some(ref a) = parsed_args {
                                sig = inspect_window_semantic_sig_with_wid(Some(a), out_wid);
                            }
                        }
                        // Include deterministic output hash in `cycle_records` semantic_sig so
                        // variable-length cycle detection (e.g. PageDown -> inspect_window x3)
                        // never falsely hard-stops when observed page content is actually changing.
                        inspect_cycle_sig_override =
                            Some(format!("{}|out={:016x}", sig, fnv1a_64_str(&out_text)));
                        if last_inspect_obs
                            .insert(sig.clone(), out_text.clone())
                            .is_some_and(|prev_out| prev_out != out_text)
                        {
                            inspect_obs_changed = true;
                            no_change_streak = 0;
                            total_no_change_streak = 0;
                            total_no_change_nudged = false;
                        }
                        if recent_inspect_calls.len() >= 32 {
                            recent_inspect_calls.pop_front();
                        }
                        recent_inspect_calls.push_back((
                            sig.clone(),
                            format!("{}:{:016x}", out_text.len(), fnv1a_64_str(&out_text)),
                        ));
                        if is_filtered_inspect_zero_matches(&out_text) {
                            let explicit_wid = parsed_args
                                .as_ref()
                                .and_then(|a| a.get("window_id"))
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let norm_filter = parsed_args
                                .as_ref()
                                .and_then(|a| a.get("filter"))
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().to_lowercase())
                                .unwrap_or_default();
                            if !norm_filter.is_empty() {
                                let bucket_wid = if !out_wid.is_empty() {
                                    out_wid
                                } else {
                                    explicit_wid.unwrap_or(last_active_win_id.as_str())
                                };
                                if bucket_wid != inspect_zero_match_wid {
                                    inspect_zero_match_wid = bucket_wid.to_string();
                                    inspect_zero_match_filters.clear();
                                    inspect_zero_match_nudged = false;
                                }
                                // Preserve the live background target emitted by `exec.rs`
                                // (derived from live `!w.active`) rather than cached foreground ID.
                                inspect_zero_match_explicit_wid =
                                    inspect_window_zero_match_target_wid(&out_text)
                                        .map(str::to_string);
                                inspect_zero_match_filters.insert(norm_filter);
                            }
                        } else {
                            inspect_zero_match_wid.clear();
                            inspect_zero_match_explicit_wid = None;
                            inspect_zero_match_filters.clear();
                            inspect_zero_match_nudged = false;
                        }
                    } else {
                        inspect_zero_match_wid.clear();
                        inspect_zero_match_explicit_wid = None;
                        inspect_zero_match_filters.clear();
                        inspect_zero_match_nudged = false;
                        recent_inspect_calls.clear();
                    }
                    let same_or_noop = if is_mutating_gui {
                        !had_change
                    } else {
                        out_text == last_out
                    };
                    if sig == last_sig && same_or_noop {
                        repeat_count += 1;
                    } else {
                        last_sig = sig;
                        repeat_count = 0;
                        repeat_nudged = false;
                    }
                    // Successful `inspect_window` queries are governed by normalized semantic
                    // repeat detection (`repeat_count`) and the dedicated zero-match filter nudge
                    // rather than raw identical-output counting, so distinct keywords are never
                    // falsely hard-stopped or given unrelated `open_file` nudges.
                    let track_same_out = tc.name != "inspect_window" || is_err;
                    if track_same_out
                        && tc.name == last_tool_name
                        && out_text == last_out
                        && !out_text.is_empty()
                        && !(is_mutating_gui && had_change)
                        && !unmeasured_distinct_paste
                    {
                        same_out_streak += 1;
                    } else {
                        last_tool_name = tc.name.clone();
                        last_out = out_text.clone();
                        same_out_streak = 0;
                        same_out_nudged = false;
                    }
                    let active_win_changed = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("active_window_changed"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    let title_changed = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("title_changed"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    let cancelled_gate = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("cancelled_by_user"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    let cur_clicked_ctrl = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("clicked_control"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let idempotent_sig = if !is_err && !cancelled_gate {
                        normalize_idempotent_action_sig(
                            &tc.name,
                            parsed_args.as_ref(),
                            parsed_receipt.as_ref(),
                            &last_active_win_id,
                        )
                    } else {
                        None
                    };
                    let acted_ctrl_changed = if tc.name == "click_point" {
                        matches!(
                            (last_clicked_control.as_deref(), cur_clicked_ctrl),
                            (Some(prev), Some(cur)) if prev != cur
                        )
                    } else if tc.name == "act_control" {
                        parsed_args
                            .as_ref()
                            .and_then(|a| a.get("key"))
                            .and_then(|v| v.as_str())
                            .map(guardrails::normalize_control_key)
                            .filter(|k| !k.is_empty())
                            .is_some_and(|key| {
                                let prefix = format!("[{}] ", key);
                                parsed_receipt
                                    .as_ref()
                                    .and_then(|v| v.get("ui_changed"))
                                    .and_then(|x| x.as_array())
                                    .is_some_and(|arr| {
                                        arr.iter()
                                            .filter_map(|item| item.as_str())
                                            .any(|s| s.starts_with(&prefix))
                                    })
                            })
                    } else {
                        false
                    };
                    let mut two_cycle_detected_cycles = 0usize;
                    if let Some((norm_sig, label)) = idempotent_sig {
                        if active_win_changed || title_changed {
                            exact_sig_last.clear();
                            exact_sig_streak = 0;
                            exact_sig_last_label.clear();
                            recent_idempotent_sigs.clear();
                            two_cycle_nudged = false;
                        } else if norm_sig == exact_sig_last && !acted_ctrl_changed {
                            exact_sig_streak += 1;
                            exact_sig_last_label = label.clone();
                        } else {
                            exact_sig_last = norm_sig.clone();
                            exact_sig_streak = 1;
                            exact_sig_last_label = label.clone();
                        }
                        if !active_win_changed && !title_changed {
                            if acted_ctrl_changed {
                                recent_idempotent_sigs.clear();
                                two_cycle_nudged = false;
                            } else {
                                if recent_idempotent_sigs.len() >= 6 {
                                    recent_idempotent_sigs.pop_front();
                                }
                                recent_idempotent_sigs.push_back((norm_sig, label));
                                if let Some((cycles, la, lb)) =
                                    detect_two_cycle_oscillation(&recent_idempotent_sigs)
                                {
                                    two_cycle_detected_cycles = cycles;
                                    if cycles == 2 && !two_cycle_nudged {
                                        two_cycle_nudged = true;
                                        two_cycle_nudge_now = Some((la, lb));
                                    }
                                }
                            }
                        }
                        if exact_sig_streak == 2 || exact_sig_streak == 3 {
                            exact_sig_nudge_now = Some((
                                exact_sig_streak,
                                exact_sig_last_label.clone(),
                                cur_clicked_ctrl.map(|s| s.to_string()),
                            ));
                        }
                    } else {
                        exact_sig_last.clear();
                        exact_sig_streak = 0;
                        exact_sig_last_label.clear();
                        recent_idempotent_sigs.clear();
                        two_cycle_nudged = false;
                    }
                    if !is_err && !cancelled_gate {
                        if active_win_changed || title_changed {
                            last_click_mismatch = None;
                        } else if tc.name == "click_point" {
                            if parsed_receipt
                                .as_ref()
                                .and_then(|v| v.get("target_mismatch"))
                                .and_then(|x| x.as_bool())
                                == Some(true)
                            {
                                let mm_wid = parsed_receipt
                                    .as_ref()
                                    .and_then(|v| v.get("active_window_id"))
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                                    .unwrap_or_else(|| last_active_win_id.clone());
                                let intended = parsed_receipt
                                    .as_ref()
                                    .and_then(|v| v.get("intended_target"))
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("target")
                                    .to_string();
                                let actual = parsed_receipt
                                    .as_ref()
                                    .and_then(|v| v.get("actual_control"))
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("wrong control")
                                    .to_string();
                                last_click_mismatch = Some((mm_wid, intended, actual));
                            } else {
                                last_click_mismatch = None;
                            }
                        } else if matches!(
                            tc.name.as_str(),
                            "act_control" | "window_action" | "launch_app" | "open_file" | "drag_point"
                        ) {
                            last_click_mismatch = None;
                        } else if tc.name == "send_keys" {
                            if let Some(a) = parsed_args.as_ref() {
                                if !is_blind_spreadsheet_value_send_keys(a) {
                                    last_click_mismatch = None;
                                }
                            }
                        }
                    }
                    if active_win_changed || title_changed {
                        last_clicked_control = None;
                    } else if tc.name == "click_point" && !is_err && !cancelled_gate {
                        last_clicked_control = cur_clicked_ctrl.map(|s| s.to_string());
                    } else if is_action_tool && !is_err {
                        last_clicked_control = None;
                    }
                    if tc.name == "search_files" {
                        search_files_streak += 1;
                    } else {
                        search_files_streak = 0;
                    }
                    let clear_ignored_now = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("clear_ignored_by_canvas"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    if clear_ignored_now {
                        clear_ignored_streak += 1;
                    } else if is_action_tool {
                        clear_ignored_streak = 0;
                        clear_ignored_nudged = false;
                    }
                    let overlay_popup_now = parsed_receipt
                        .as_ref()
                        .and_then(|v| v.get("overlay_popup_detected"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false);
                    if (repeat_count >= 2 && track_same_out)
                        || exact_sig_streak >= 4
                        || two_cycle_detected_cycles >= 3
                        || visual_noop_streak >= 4
                        || nearby_noop_streak >= 4
                        || total_no_change_streak >= 6
                        || focus_cycle_wraps >= 2
                        || search_files_streak >= 6
                        || clear_ignored_streak >= 3
                    {
                        stopped_by_repeat = true;
                    }
                    if !is_err && (active_win_changed || title_changed) {
                        prior_shot = None;
                        latest_turn_shot = None;
                        failure_guard.reset();
                        failure_guard_break_now = None;
                        failure_guard_nudge_now = None;
                    }
                    if is_err {
                        consecutive_errors += 1;
                        let err_wid = resolve_tool_error_window_id(
                            parsed_args.as_ref(),
                            parsed_receipt.as_ref(),
                            &last_active_win_id,
                        );
                        match failure_guard.record_error(
                            &tc.name,
                            &err_wid,
                            &out_text,
                            parsed_receipt.as_ref(),
                        ) {
                            FailureGuardAction::None => {}
                            FailureGuardAction::Nudge {
                                tool_name,
                                error_reason,
                            } => {
                                failure_guard_nudge_now = Some((tool_name, error_reason));
                                adaptive_think_reason = Some("stuck_recovery");
                                retry_temperature = Some(0.2);
                            }
                            FailureGuardAction::HardBreak {
                                tool_name,
                                error_reason,
                            } => {
                                failure_guard_break_now = Some((tool_name, error_reason));
                            }
                        }
                        if out_text.contains("\"target_missing_in_crop\":true") {
                            missing_crop_streak += 1;
                            if let Ok(v) = serde_json::from_str::<Value>(&out_text) {
                                if let Some(arr) = v.get("coarse").and_then(|c| c.as_array()) {
                                    if let (Some(cx), Some(cy)) = (
                                        arr.first().and_then(|x| x.as_i64()),
                                        arr.get(1).and_then(|y| y.as_i64()),
                                    ) {
                                        last_missing_crop_pt = Some((cx as i32, cy as i32));
                                    }
                                }
                            }
                        } else {
                            missing_crop_streak = 0;
                            missing_crop_nudged = false;
                        }
                    } else {
                        consecutive_errors = 0;
                        failure_guard.reset();
                        failure_guard_break_now = None;
                        failure_guard_nudge_now = None;
                        missing_crop_streak = 0;
                        missing_crop_nudged = false;
                    }
                    // Update adaptive short-thinking signals: keep fast steps thinking-free
                    // while engaging a bounded 256-token reflection on errors, stuck streaks,
                    // zoomed coordinate inspection, crosshair verification, or deep checkpoints.
                    if failure_guard_nudge_now.is_some() {
                        adaptive_think_reason = Some("stuck_recovery");
                    } else if is_err {
                        adaptive_think_reason = Some("tool_error");
                    } else if tc.name == "zoom_region" {
                        adaptive_think_reason = Some("zoom_inspect");
                    } else if exact_sig_streak == 2
                        || exact_sig_streak == 3
                        || two_cycle_nudge_now.is_some()
                    {
                        adaptive_think_reason = Some("stuck_recovery");
                        retry_temperature = Some(0.2);
                    } else if repeat_count == 1
                        || no_change_streak >= 2
                        || clear_ignored_now
                        || overlay_popup_now
                        || (is_mutating_gui && same_out_streak >= 2)
                    {
                        adaptive_think_reason = Some("stuck_recovery");
                    }
                    if ((!is_err && !cancelled_gate && !receipt_cancelled_or_not_ok)
                        || partial_input_mutated)
                        && is_visual_mutating_tool(&tc.name)
                    {
                        self.mark_visual_dirty(VisualDirtyReason::MutatedAfterVisual);
                        turn_mutated_since_shot = true;
                        latest_turn_shot = None;
                        for p in &mut pending_images {
                            p.full_window = None;
                        }
                        if full_window_meta.is_none()
                            && matches!(
                                tc.name.as_str(),
                                "draw_path" | "window_action" | "launch_app"
                            )
                        {
                            prior_shot = None;
                        }
                    } else if tc.name == "draw_path"
                        && is_err
                        && draw_path_failed_with_partial_mutation(
                            parsed_receipt.as_ref(),
                            cancel.is_cancelled(),
                        )
                    {
                        self.mark_visual_dirty(VisualDirtyReason::MutatedAfterVisual);
                        turn_mutated_since_shot = true;
                        prior_shot = None;
                        latest_turn_shot = None;
                        for p in &mut pending_images {
                            p.full_window = None;
                        }
                    }
                    if !is_err
                        && img_opt.is_some()
                        && (tc.name == "inspect_window"
                            || (tc.name == "screenshot"
                                && !img_caption.starts_with("[LIVE HD REGION ZOOM"))
                            || img_caption.starts_with("[LIVE SCREENSHOT"))
                    {
                        self.visual_dirty = None;
                    }
                    if !is_err
                        && matches!(
                            tc.name.as_str(),
                            "read_file" | "run_command" | "open_file" | "delegate_worker"
                        )
                    {
                        unread_input_files.clear();
                    }
                    self.history.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": out_text,
                    }));
                    let ui_or_title_changed = !is_err
                        && !paste_explicitly_unverified
                        && (active_win_changed
                            || title_changed
                            || inspect_obs_changed
                            || parsed_receipt.as_ref().is_some_and(|v| {
                                v.get("ui_added")
                                    .and_then(|x| x.as_array())
                                    .is_some_and(|a| !a.is_empty())
                                    || v.get("ui_changed")
                                        .and_then(|x| x.as_array())
                                        .is_some_and(|a| !a.is_empty())
                            }));
                    let cycle_had_change = if tc.name == "paste_text" {
                        parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("effect_verified").and_then(|x| x.as_bool()) == Some(true)
                        })
                    } else {
                        had_change
                    };
                    let rec_wid = inspect_out_wid.unwrap_or_else(|| {
                        resolve_cycle_window_id(
                            parsed_args.as_ref(),
                            parsed_receipt.as_ref(),
                            &last_active_win_id,
                        )
                    });
                    let cycle_sig = inspect_cycle_sig_override.unwrap_or_else(|| {
                        build_cycle_semantic_sig(
                            &tc.name,
                            parsed_args.as_ref(),
                            parsed_receipt.as_ref(),
                            &rec_wid,
                        )
                    });
                    cycle_records.push(CycleStepRecord {
                        tool: tc.name.clone(),
                        semantic_sig: cycle_sig,
                        window_id: rec_wid,
                        had_change: cycle_had_change,
                        ui_or_title_changed,
                        succeeded: !is_err && !cancelled_gate,
                        state_digest: latest_state_digest.clone(),
                    });
                    if is_err {
                        batch_any_err = true;
                        step_had_tool_error = true;
                    }
                    if tc.name == "zoom_region"
                        || out_text.contains("\"target_missing_in_crop\":true")
                    {
                        step_zoom_or_precision = true;
                    }
                    let seq_digest_hash = latest_state_digest
                        .as_ref()
                        .map(|g| subgoal::digest_bytes_hash(&g.pixels));
                    let screen_digest_unchanged =
                        match (&prev_state_digest_for_recovery, &latest_state_digest) {
                            (Some(prev), Some(curr)) => {
                                prev.capture_id == curr.capture_id || prev.is_near_identical(curr)
                            }
                            _ => !had_change,
                        };
                    prev_state_digest_for_recovery = latest_state_digest.clone();
                    let active_title_now = parsed_receipt
                        .as_ref()
                        .and_then(|v| {
                            v.get("active_title")
                                .or_else(|| v.get("title"))
                                .and_then(|x| x.as_str())
                        })
                        .or_else(|| last_active_win.as_ref().map(|w| w.title.as_str()))
                        .unwrap_or("");
                    let active_wid_now = parsed_receipt
                        .as_ref()
                        .and_then(|v| {
                            v.get("active_window_id")
                                .or_else(|| v.get("window_id"))
                                .and_then(|x| x.as_str())
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or(last_active_win_id.as_str());
                    let (seq_ms, seq_prog) = subgoal::extract_step_milestones(
                        &tc.name,
                        parsed_args.as_ref(),
                        parsed_receipt.as_ref(),
                        is_err,
                        had_change || ui_or_title_changed,
                        active_wid_now,
                        active_title_now,
                        seq_digest_hash,
                        steps.len(),
                    );
                    batch_milestones.extend(seq_ms);
                    batch_any_verified_progress |= seq_prog;

                    let req_wid_opt = parsed_args
                        .as_ref()
                        .and_then(|a| a.get("window_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty());
                    let rec_click_pt = if matches!(tc.name.as_str(), "click_point" | "drag_point") {
                        parsed_args.as_ref().and_then(|a| {
                            if tc.name == "drag_point" {
                                Some((
                                    a.get("from_x")?.as_i64()? as i32,
                                    a.get("from_y")?.as_i64()? as i32,
                                ))
                            } else {
                                Some((
                                    a.get("x")?.as_i64()? as i32,
                                    a.get("y")?.as_i64()? as i32,
                                ))
                            }
                        })
                    } else {
                        None
                    };
                    let rec_action_key =
                        subgoal::extract_action_key(&tc.name, parsed_args.as_ref());
                    let rec_scroll_dir =
                        subgoal::extract_scroll_direction(&tc.name, parsed_args.as_ref());
                    let rec_unmeasured = draw_verify_uncertain
                        || unmeasured_distinct_paste
                        || unmeasured_intermediate_click
                        || parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("visual_changed").is_some_and(Value::is_null)
                                && v.get("screen_changed").and_then(|x| x.as_bool()) != Some(true)
                                && matches!(
                                    tc.name.as_str(),
                                    "click_point" | "drag_point" | "draw_path" | "scroll"
                                )
                        });
                    let rec_intentional_switch = tc.name == "launch_app"
                        || (tc.name == "window_action"
                            && parsed_args
                                .as_ref()
                                .and_then(|a| a.get("action"))
                                .and_then(|v| v.as_str())
                                .is_some_and(|act| {
                                    matches!(act, "focus" | "restore" | "maximize")
                                }));
                    let rec_dialog_controls = parsed_receipt.as_ref().is_some_and(|v| {
                        v.get("dialog_controls")
                            .and_then(|x| x.as_array())
                            .is_some_and(|a| !a.is_empty())
                    });
                    let rec_focus_failed = (tc.name == "screenshot"
                        && parsed_receipt
                            .as_ref()
                            .and_then(|v| v.get("focus_activated"))
                            .and_then(|x| x.as_bool())
                            == Some(false))
                        || (tc.name == "launch_app"
                            && parsed_receipt
                                .as_ref()
                                .and_then(|v| v.get("focused_after"))
                                .and_then(|x| x.as_bool())
                                == Some(false))
                        || (tc.name == "window_action"
                            && parsed_args
                                .as_ref()
                                .and_then(|a| a.get("action"))
                                .and_then(|v| v.as_str())
                                == Some("focus")
                            && (is_err
                                || parsed_receipt
                                    .as_ref()
                                    .and_then(|v| v.get("ok"))
                                    .and_then(|x| x.as_bool())
                                    == Some(false)));
                    let rec_active_size = last_active_win
                        .as_ref()
                        .and_then(window_bounds_size)
                        .or_else(|| {
                            parsed_receipt
                                .as_ref()
                                .and_then(|v| {
                                    v.get("active_bounds")
                                        .or_else(|| v.get("bounds"))
                                        .and_then(|x| x.as_str())
                                })
                                .and_then(|b| {
                                    let tmp = WindowInfo {
                                        bounds: Some(b.to_string()),
                                        ..Default::default()
                                    };
                                    window_bounds_size(&tmp)
                                })
                        });
                    if let Some(hit) = recovery_advisor.observe_step(
                        &subgoal::RecoveryStepObservation {
                            tool_name: &tc.name,
                            is_err,
                            unmeasured: rec_unmeasured,
                            intentional_window_switch: rec_intentional_switch,
                            dialog_controls_surfaced: rec_dialog_controls,
                            had_visual_or_ui_change: had_change || ui_or_title_changed,
                            active_window_changed: active_win_changed,
                            title_changed,
                            focused_changed,
                            overlay_popup_detected: overlay_popup_now,
                            focus_failed: rec_focus_failed,
                            requested_window_id: req_wid_opt,
                            active_window_id: active_wid_now,
                            active_window_title: active_title_now,
                            active_window_size: rec_active_size,
                            click_point: rec_click_pt,
                            action_key: rec_action_key.as_deref(),
                            scroll_direction: rec_scroll_dir,
                            screen_digest_unchanged,
                            text_excerpt: &out_text,
                        },
                    ) {
                        tracing::info!(
                            "agent recovery advisor triggered {:?} (escalate={})",
                            hit.kind,
                            hit.escalate_tier
                        );
                        if hit.escalate_tier {
                            step_recovery_triggered = true;
                            adaptive_think_reason = Some("stuck_recovery");
                        }
                        batch_recovery_cues.push(hit.cue);
                    }
                    if let Some(img) = img_opt {
                        if tc.name == "recall_screen" && !is_err {
                            img_caption = "[RECALLED HISTORICAL SCREENSHOT — read-only memory snapshot from earlier in this session; NOT the current live desktop]".to_string();
                        }
                        if img_caption.starts_with("[LIVE ") {
                            shot_taken_after_last_action = true;
                        }
                        if img_caption.starts_with("[LIVE SCREENSHOT")
                            && backend.available_memory_mb().is_none_or(|mb| mb >= 512)
                        {
                            let mem_win = full_window_meta
                                .as_ref()
                                .map(|(w, _, _)| w)
                                .or(last_visual_win.as_ref())
                                .or(captured_window.as_ref());
                            if let Some(mw) = mem_win {
                                self.screen_memory
                                    .record_data_url(mw, &img, &tc.name, None);
                            }
                        }
                        if matches!(tc.name.as_str(), "screenshot" | "zoom_region") && !is_err {
                            took_screenshot_this_turn = true;
                            failure_guard.reset();
                        }
                        let live_shot_wid = full_window_meta
                            .as_ref()
                            .map(|(w, _, _)| w.id.as_str())
                            .or_else(|| {
                                if img_caption.starts_with("[LIVE SCREENSHOT") {
                                    last_visual.as_ref().map(|lv| lv.window_id.as_str())
                                } else {
                                    None
                                }
                            });
                        if let Some(shot_wid) = live_shot_wid {
                            let mut merged_motion: Option<MotionRingBuffer> = None;
                            if let Some((twid, tbuf)) = think_motion.take() {
                                if twid == shot_wid {
                                    merged_motion = Some(tbuf);
                                }
                            }
                            if let Some(obuf) = step_observe_motion.take() {
                                match merged_motion.as_mut() {
                                    Some(existing) => existing.extend_from(obuf),
                                    None => merged_motion = Some(obuf),
                                }
                            }
                            if let Some(mbuf) = merged_motion {
                                let final_thumb = last_visual
                                    .as_ref()
                                    .filter(|lv| lv.window_id == shot_wid)
                                    .and_then(|lv| thumb_from_gray(lv.width, lv.height, &lv.gray));
                                let sampled =
                                    mbuf.sample_distinct(final_thumb.as_ref(), Instant::now());
                                if !sampled.is_empty() {
                                    tracing::info!(
                                        "agent attached {} motion trajectory frame(s) (polls={}, changes={}, window={}) before screenshot #{}",
                                        sampled.len(),
                                        mbuf.total_polls(),
                                        mbuf.total_changes(),
                                        shot_wid,
                                        screenshot_seq
                                    );
                                    for mf in sampled {
                                        pending_images.push(PendingImage {
                                            url: mf.data_url,
                                            caption: mf.caption,
                                            full_window: None,
                                        });
                                    }
                                }
                            }
                        }
                        pending_images.push(PendingImage {
                            url: img,
                            caption: img_caption,
                            full_window: full_window_meta,
                        });
                    }
                    if tc.name == "listen_system_audio" {
                        if let Some(ms) = parsed_receipt
                            .as_ref()
                            .and_then(|v| v.get("max_seq"))
                            .and_then(|v| v.as_u64())
                        {
                            self.last_sys_audio_seq = self.last_sys_audio_seq.max(ms);
                        }
                    }
                    if let Some((tool_name, error_reason)) = failure_guard_break_now.take() {
                        tracing::warn!(
                            "agent consecutive-failure circuit breaker triggered: tool='{}' streak={} err={}",
                            tool_name,
                            failure_guard.streak(),
                            error_reason
                        );
                        // Answer remaining batched tool_call_ids before repairing history so
                        // earlier receipts in this batch (e.g. `input_dispatched: true` followed
                        // by failed Enter) are preserved rather than truncated.
                        if tc_idx + 1 < batch_len {
                            for rem in &res.tool_calls[tc_idx + 1..] {
                                self.history.push(json!({
                                    "role": "tool",
                                    "tool_call_id": rem.id,
                                    "content": json!({
                                        "ok": false,
                                        "skipped": true,
                                        "error": format!(
                                            "skipped batched tool '{}' because consecutive-failure circuit breaker stopped after '{}'",
                                            rem.name, tool_name
                                        )
                                    })
                                    .to_string(),
                                }));
                            }
                        }
                        self.repair_interrupted_history();
                        let reply = format_failure_guard_reply(&tool_name, &error_reason);
                        self.history
                            .push(json!({"role": "assistant", "content": reply.clone()}));
                        kv.schedule_keepalive(cfg.model.clone(), 450);
                        return AgentRunResult {
                            reply,
                            calls,
                            steps,
                            metrics: snapshot_complex_metrics(
                                &tiered_router,
                                &recovery_advisor,
                                &subgoal_tracker,
                            ),
                            error: None,
                        };
                    }
                    if consecutive_errors >= 5 {
                        self.reset();
                        return AgentRunResult {
                            reply: "连续多次桌面工具执行失败，已停止本轮。".into(),
                            calls,
                            steps,
                            metrics: snapshot_complex_metrics(
                                &tiered_router,
                                &recovery_advisor,
                                &subgoal_tracker,
                            ),
                            error: None,
                        };
                    }
                    // Abort remaining calls in a sequential batch after any tool error,
                    // unsuccessful/cancelled/ignored receipt, or repeat-limit trigger so a
                    // dependent call (e.g. implicit-target `paste_text(..., submit=true)`) never
                    // executes against stale focus/window state or duplicates repeated pastes.
                    let batch_step_failed = is_err
                        || parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("ok").and_then(|x| x.as_bool()) == Some(false)
                                || v.get("cancelled_by_user").and_then(|x| x.as_bool())
                                    == Some(true)
                                || v.get("clear_ignored_by_canvas").and_then(|x| x.as_bool())
                                    == Some(true)
                                || v.get("typed_ok").and_then(|x| x.as_bool()) == Some(false)
                        });
                    let any_remaining_implicit_action = res
                        .tool_calls
                        .get(tc_idx + 1..)
                        .unwrap_or(&[])
                        .iter()
                        .any(|ntc| {
                            let next_is_act = matches!(
                                ntc.name.as_str(),
                                "act_control"
                                    | "send_keys"
                                    | "paste_text"
                                    | "scroll"
                                    | "click_point"
                                    | "drag_point"
                                    | "draw_path"
                                    | "window_action"
                            );
                            let has_explicit_wid = serde_json::from_str::<Value>(&ntc.arguments)
                                .ok()
                                .and_then(|a| {
                                    a.get("window_id")
                                        .and_then(|v| v.as_str())
                                        .map(|s| !s.is_empty())
                                })
                                .unwrap_or(false);
                            next_is_act && !has_explicit_wid
                        });
                    let screenshot_focus_failed = tc.name == "screenshot"
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("focus_activated").and_then(|x| x.as_bool()) == Some(false)
                        });
                    let launch_focus_failed = tc.name == "launch_app"
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("focused_after").and_then(|x| x.as_bool()) == Some(false)
                        });
                    let paste_focus_uncertain = tc.name == "paste_text"
                        && parsed_receipt.as_ref().is_some_and(|v| {
                            v.get("input_dispatched").and_then(|x| x.as_bool()) == Some(true)
                                && v.get("active_window_id").is_some_and(Value::is_null)
                        });
                    let unexpected_focus_loss = (active_win_changed
                        || screenshot_focus_failed
                        || launch_focus_failed
                        || paste_focus_uncertain)
                        && any_remaining_implicit_action;
                    let remaining_has_mutating = res
                        .tool_calls
                        .get(tc_idx + 1..)
                        .unwrap_or(&[])
                        .iter()
                        .any(|ntc| {
                            matches!(
                                ntc.name.as_str(),
                                "act_control"
                                    | "send_keys"
                                    | "paste_text"
                                    | "scroll"
                                    | "click_point"
                                    | "drag_point"
                                    | "draw_path"
                                    | "window_action"
                                    | "launch_app"
                                    | "open_file"
                                    | "write_file"
                                    | "edit_file"
                                    | "move_file"
                                    | "run_command"
                                    | "desktop_overlay"
                                    | "delegate_worker"
                            )
                        });
                    let mid_batch_cycle_hit = tc_idx + 1 < batch_len
                        && (is_mutating_gui || remaining_has_mutating)
                        && matches!(
                            detect_stuck_cycle(
                                &cycle_records,
                                total_no_change_streak,
                                cycle_warning.as_ref(),
                            ),
                            CycleDecision::Nudge { .. } | CycleDecision::Stop { .. }
                        );
                    if (batch_step_failed
                        || stopped_by_repeat
                        || unexpected_focus_loss
                        || mid_batch_cycle_hit)
                        && tc_idx + 1 < batch_len
                    {
                        let abort_reason = if unexpected_focus_loss && !batch_step_failed {
                            format!(
                                "skipped batched implicit-target tool '{{}}' because active foreground window changed during '{}'; inspect the new active window before retrying",
                                tc.name
                            )
                        } else if (stopped_by_repeat || mid_batch_cycle_hit) && !batch_step_failed {
                            format!(
                                "skipped batched tool '{{}}' because repeat/cycle protection stopped after '{}'",
                                tc.name
                            )
                        } else {
                            format!(
                                "skipped batched tool '{{}}' because earlier batched tool '{}' did not succeed; inspect state and fix before retrying",
                                tc.name
                            )
                        };
                        tracing::info!(
                            "agent skipping {} remaining batched tool call(s) after '{}' (failed={}, repeat={}, focus_loss={}, cycle={})",
                            batch_len - tc_idx - 1,
                            tc.name,
                            batch_step_failed,
                            stopped_by_repeat,
                            unexpected_focus_loss,
                            mid_batch_cycle_hit
                        );
                        for rem in &res.tool_calls[tc_idx + 1..] {
                            self.history.push(json!({
                                "role": "tool",
                                "tool_call_id": rem.id,
                                "content": json!({
                                    "ok": false,
                                    "skipped": true,
                                    "error": abort_reason.replacen("{}", &rem.name, 1),
                                })
                                .to_string(),
                            }));
                        }
                        break;
                    }
                }
            }

            let new_sys_audio = self
                .system_audio
                .as_ref()
                .map(|sa| sa.poll_transcripts_since(self.last_sys_audio_seq))
                .unwrap_or_default();
            if let Some(max_s) = new_sys_audio.iter().map(|s| s.seq).max() {
                self.last_sys_audio_seq = self.last_sys_audio_seq.max(max_s);
            }
            let sys_audio_block = if new_sys_audio.is_empty() {
                None
            } else {
                Some(format_system_audio_block(&new_sys_audio))
            };

            if !pending_images.is_empty() {
                let has_live_screenshot = pending_images
                    .iter()
                    .any(|item| item.caption.starts_with("[LIVE "));
                if has_live_screenshot {
                    // KV-cache-preserving append-only vision window: mutating an earlier image
                    // invalidates KVMem prefix reuse (`own/continuation`) and forces thousands of
                    // tokens to re-prefill. With KVMem pinning only the latest image in hot VRAM
                    // and archiving older frames in host RAM, keep live screenshots append-only
                    // across the full turn (default 28), while SSE engine-error recovery still
                    // prunes gracefully if talking to an older server with tighter mandatory limits.
                    let max_window = std::env::var("DIVE_VISION_WINDOW_MAX")
                        .ok()
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(default_vision_window_max);
                    let current_live = count_live_screenshots(&self.history);
                    if max_window == 0 {
                        let keep_prior = if action_since_last_shot { 0 } else { 1 };
                        prune_stale_screenshots(&mut self.history, keep_prior);
                    } else if current_live >= max_window {
                        prune_stale_screenshots(&mut self.history, 2.min(max_window));
                    }
                    if shot_taken_after_last_action {
                        action_since_last_shot = false;
                    }
                }
                let msg_idx = self.history.len();
                let mut parts: Vec<Value> = Vec::with_capacity(pending_images.len() * 2);
                let mut captions: Vec<String> = Vec::with_capacity(pending_images.len());
                let mut pushed_full_shot: Option<SavedWindowShot> = None;
                for item in pending_images {
                    let part_idx = parts.len();
                    parts.push(json!({"type": "image_url", "image_url": {"url": item.url}}));
                    captions.push(item.caption);
                    if let Some((window, window_size, captured_at)) = item.full_window {
                        pushed_full_shot = Some(SavedWindowShot {
                            window,
                            window_size,
                            history_image: (msg_idx, part_idx),
                            captured_at,
                        });
                    }
                }
                if let Some(ref audio_txt) = sys_audio_block {
                    captions.push(audio_txt.clone());
                }
                parts.push(json!({"type": "text", "text": captions.join("\n")}));
                self.history.push(json!({"role": "user", "content": parts}));
                if let Some(shot) = pushed_full_shot {
                    if history_has_live_image_at(&self.history, shot.history_image) {
                        latest_turn_shot = Some(shot);
                        prior_shot = None;
                        turn_mutated_since_shot = false;
                    }
                }
            } else if let Some(audio_txt) = sys_audio_block {
                self.history.push(json!({
                    "role": "user",
                    "content": audio_txt
                }));
            }

            subgoal_tracker.record_step(&batch_milestones, batch_any_verified_progress);
            tiered_router.record_step_outcome(!batch_any_err, batch_any_verified_progress);
            for manifest in batch_worker_manifests.drain(..) {
                self.history.push(json!({
                    "role": "user",
                    "content": manifest
                }));
            }
            let nudge_baseline_len = self.history.len();

            if clear_ignored_streak >= 1 && !clear_ignored_nudged && !stopped_by_repeat {
                clear_ignored_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: `Ctrl+A` / `Delete` had NO effect in this custom visual/canvas text field. STOP sending `Ctrl+A` or `Delete` — use repeated `Backspace` keys (`send_keys(chords=[{\"key\":\"backspace\",\"repeat\":16}])`) to erase the existing text first, verify it is cleared in the screenshot, and only then type the new text."
                }));
            } else if doc_backspace_steps >= 2
                && !doc_undo_nudged
                && !visual_only_window
                && !stopped_by_repeat
            {
                doc_undo_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: Repeated Backspace/Delete keystrokes inside a document editor risk accidentally erasing surrounding titles or body text. In standard desktop editors, use Ctrl+Z (Cmd+Z on macOS) to cleanly undo an accidental edit, or use Find & Replace (Ctrl+H) to remove an exact mistaken string instead of counting Backspace presses."
                }));
            } else if visual_noop_streak == 2
                && !visual_noop_nudged
                && repeat_count == 0
                && exact_sig_nudge_now.is_none()
            {
                visual_noop_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: Your last 2 identical visual actions (clicks/drags/draw_path) produced `visual_changed=false`. Check FIRST whether a floating popup, modal dialog, or browser translation bubble is blocking the target (or whether the active drawing tool / editable canvas area needs to be selected) — close any blocking popup (`×` / `Not Now` / `Escape`) before retrying! Otherwise inspect active controls (`inspect_window`), use numbered Set-of-Mark `#1..#24` badges (`click_point(candidate_id=...)`), or double-click directly on the editable canvas/text element instead of retrying the same toolbar spot."
                }));
            } else if nearby_noop_streak == 2 && !nearby_noop_nudged && repeat_count == 0 {
                nearby_noop_nudged = true;
                let (nx, ny) = last_noop_click_pt
                    .or(last_noop_req_pt)
                    .unwrap_or((0, 0));
                let nudge = if last_noop_was_drag {
                    format!(
                        "SYSTEM CHECK: Your last 2 `drag_point` calls starting near ({}, {}) both produced `visual_changed=false`. Do NOT assume a popup is blocking input — compare the red start crosshair `({},{})` on the latest screenshot against the 100..900 border rulers (red dashed lines = 500,500; NEVER use raw pixel coords) and shift `(from_x, from_y)` directly onto the draggable knob/item center (or, for a slider track, call `click_point(x, y, refine=false)` directly at the desired position along the track instead of dragging).",
                        nx, ny, nx, ny
                    )
                } else {
                    format!(
                        "SYSTEM CHECK: Your last 2 clicks near ({}, {}) both produced `visual_changed=false`. Check whether an obstructing popup/modal is intercepting clicks (dismiss it via `×` or `Escape` first), or inspect active controls (`inspect_window`), pick a distinct Set-of-Mark `#id`, or double-click directly on the editable canvas/text element instead of nudging the same zero-change toolbar/ribbon spot again.",
                        nx, ny
                    )
                };
                self.history.push(json!({
                    "role": "user",
                    "content": nudge
                }));
            } else if draw_unchanged_in_batch
                && total_no_change_streak >= 2
                && !total_no_change_nudged
                && !stopped_by_repeat
                && repeat_count == 0
                && !visual_noop_nudged
                && !nearby_noop_nudged
            {
                total_no_change_nudged = true;
                adaptive_think_reason = Some("stuck_recovery");
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: Your last 2 GUI actions produced no confirmed strokes on the surface (`unchanged/draw_visual`). Inspect the latest screenshot carefully — verify that your coordinates fall strictly inside the active editable surface and that the currently active tool mode supports drawing — before adding any more strokes."
                }));
            } else if total_no_change_streak == 3
                && !total_no_change_nudged
                && repeat_count == 0
                && !visual_noop_nudged
                && !nearby_noop_nudged
            {
                total_no_change_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: Your last 3 consecutive GUI actions produced zero visual or state change. Inspect the latest screenshot carefully — the task/game may already have ended (e.g. completed or game over), a popup/dialog may be blocking input, or the target area is non-interactive. Switch strategy immediately or conclude cleanly with what is visible on screen."
                }));
            }
            if focus_cycle_wraps == 1 && !focus_cycle_nudged {
                focus_cycle_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: Repeating that key cycled focus all the way around the window frame back to an already-visited control without changing the main viewport. Stop repeating that key — click directly inside the main content area or send arrow/action chords (`chords=[{\"key\":\"left\"}]`) instead."
                }));
            }
            let mut pushed_failure_guard_nudge = false;
            if let Some((tool_name, error_reason)) = failure_guard_nudge_now.take() {
                pushed_failure_guard_nudge = true;
                tracing::info!(
                    "agent consecutive-failure guard nudging on 2x '{}' error: {}",
                    tool_name,
                    error_reason
                );
                self.history.push(json!({
                    "role": "user",
                    "content": format_failure_guard_nudge(&tool_name, &error_reason)
                }));
            }
            if missing_crop_streak >= 2 && !missing_crop_nudged && !pushed_failure_guard_nudge {
                missing_crop_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": "SYSTEM CHECK: The target was NOT visible at those coordinates twice in a row (it may have already moved in an earlier drag). Stop retrying old coordinates — call screenshot(full_screen=false) NOW to locate where the element currently sits, or reply if it is already in place."
                }));
            }

            if worker_async_started
                || worker_already_opened
                || worker_timed_out
                || post_worker_churn_steps >= 3
                || post_worker_total_steps >= 20
            {
                tracing::info!(
                    "agent concluding turn after worker delegation (async={}, already_opened={}, timed_out={}, post_churn={}, post_total={})",
                    worker_async_started,
                    worker_already_opened,
                    worker_timed_out,
                    post_worker_churn_steps,
                    post_worker_total_steps
                );
                break;
            }

            if (last_tool_name == "inspect_window" && repeat_count >= 2)
                || detect_inspect_window_oscillation(&recent_inspect_calls)
                || detect_stuck_scroll_inspect_cycle(&cycle_records)
            {
                stopped_by_repeat = true;
            }

            if stopped_by_repeat {
                let pending_verify_nudge = if !final_verify_nudged && !hard_block_repeat {
                    final_verify::check_uncommitted_ui_action(
                        prompt,
                        "",
                        &last_ctrl_map,
                        visual_only_window,
                        visual_mutations,
                        commit_action_performed,
                    )
                    .or_else(|| {
                        final_verify::check_multi_subgoal_visual_checklist(
                            prompt,
                            "",
                            visual_only_window,
                            visual_mutations,
                        )
                    })
                } else {
                    None
                };
                if let Some(nudge) = pending_verify_nudge {
                    tracing::warn!(
                        "agent granting one final verification nudge turn before stopped_by_repeat exit: {}",
                        nudge.chars().take(120).collect::<String>()
                    );
                    final_verify_nudged = true;
                    step_final_verify_failed = true;
                    stopped_by_repeat = false;
                    repeat_count = 0;
                    exact_sig_streak = 0;
                    visual_noop_streak = 0;
                    nearby_noop_streak = 0;
                    total_no_change_streak = 0;
                    no_change_streak = 0;
                    recent_idempotent_sigs.clear();
                    recent_inspect_calls.clear();
                    adaptive_think_reason = Some("stuck_recovery");
                    retry_temperature = Some(0.2);
                    self.history.push(json!({
                        "role": "user",
                        "content": format!(
                            "SYSTEM CHECK: Repeated attempts on `{}` stopped making progress — move ON from that stuck gesture immediately. {}",
                            last_tool_name, nudge
                        )
                    }));
                    continue 'agent_loop;
                }
                tracing::info!(
                    "agent detected repeated identical call '{}' with unchanged state; synthesizing grounded reply",
                    last_tool_name
                );
                break 'agent_loop;
            }

            if let Some((la, lb)) = two_cycle_nudge_now.take() {
                if !stopped_by_repeat
                    && !pushed_failure_guard_nudge
                    && repeat_count == 0
                    && exact_sig_nudge_now.is_none()
                {
                    self.history.push(json!({
                        "role": "user",
                        "content": format!(
                            "SYSTEM CHECK: You have alternated between the same two GUI actions (`{}` <-> `{}`) twice in a row without breaking the pattern. A prerequisite tool, card, or mode may need to be re-selected before each action, or two nearby coordinates may be accidentally hitting the SAME control (check the red crosshair against the 100..900 border rulers: DOWN = LARGER y, UP = SMALLER y). Inspect the latest screenshot carefully and change your coordinates/sequence instead of alternating between those two spots again.",
                            la, lb
                        )
                    }));
                }
            }

            let mut pushed_exact_sig_nudge = false;
            if repeat_count == 1 && !repeat_nudged && !pushed_failure_guard_nudge {
                repeat_nudged = true;
                let nudge = if last_tool_name == "click_point" {
                    "SYSTEM CHECK: Your last two `click_point` calls at the exact same coordinates produced unchanged state. You likely clicked an already-active tab, missed the intended label, or hit non-clickable space. Do NOT click the same `(x, y)` again — either pass `target=\"<exact visible label>\"` to `click_point` (for 1:1 native zoom refinement), call `zoom_region(x, y)` to read exact 0..1000 ruler coordinates, switch to `run_command` for system/network diagnostics, or answer directly with what you have already verified on screen.".to_string()
                } else {
                    format!(
                        "SYSTEM CHECK: Your last two identical calls to `{}` produced unchanged state. Do NOT repeat the exact same call again — switch to a different tool/diagnostic method or reply concisely with what you have already verified.",
                        last_tool_name
                    )
                };
                self.history.push(json!({
                    "role": "user",
                    "content": nudge
                }));
            } else if let Some((streak_n, label, ctrl_opt)) = exact_sig_nudge_now.take() {
                pushed_exact_sig_nudge = true;
                let ctrl_note = match ctrl_opt {
                    Some(ref c) => format!(" (control at point is `{}`)", c),
                    None => String::new(),
                };
                let nudge = if last_tool_name == "click_point" {
                    format!(
                        "SYSTEM CHECK: You have clicked `{}` {} times in a row with no window, title, or control-state change{}. That button/tool is likely already selected or only showing hover/tooltip flicker — DO NOT click the same `(x, y)` again. Proceed directly to the next step (e.g. drag on the canvas or interact with a different target), or call `inspect_window` + `act_control`.",
                        label, streak_n, ctrl_note
                    )
                } else {
                    format!(
                        "SYSTEM CHECK: You have executed `{}` {} times in a row with no window, title, or control-state change. That control is likely already active or unresponsive — DO NOT repeat the exact same call again. Proceed directly to the next step, switch to another tool, or reply concisely with the current verified status.",
                        label, streak_n
                    )
                };
                tracing::info!(
                    "agent unconditional repeat guard nudging out of {}x identical '{}' (temp=0.2, stuck_recovery)",
                    streak_n,
                    label
                );
                self.history.push(json!({
                    "role": "user",
                    "content": nudge
                }));
            }

            if inspect_zero_match_filters.len() >= 2
                && !inspect_zero_match_nudged
                && repeat_count == 0
                && !stopped_by_repeat
                && !pushed_failure_guard_nudge
                && !pushed_exact_sig_nudge
            {
                inspect_zero_match_nudged = true;
                self.history.push(json!({
                    "role": "user",
                    "content": format_repeated_empty_inspect_nudge(
                        include_vision,
                        inspect_zero_match_explicit_wid.as_deref()
                    )
                }));
            }

            if same_out_streak >= 4
                || (same_out_streak >= 2 && same_out_nudges_total >= 1 && last_tool_name == "search_files")
            {
                tracing::info!(
                    "agent detected {} consecutive identical outputs from '{}'; synthesizing final reply",
                    same_out_streak + 1,
                    last_tool_name
                );
                break;
            } else if same_out_streak == 2 && !same_out_nudged {
                same_out_nudged = true;
                same_out_nudges_total += 1;
                tracing::info!(
                    "agent nudging out of 3x identical-output streak on '{}'",
                    last_tool_name
                );
                self.history.push(json!({
                    "role": "user",
                    "content": format!(
                        "SYSTEM CHECK: Your last 3 calls to `{}` produced the exact same output. That step is already complete (or not making progress). Do NOT repeat that script/action again — move immediately to the next remaining step (e.g., open the generated file with `open_file`) or reply with your verified summary.",
                        last_tool_name
                    )
                }));
            }

            if !stopped_by_repeat {
                for cue in batch_recovery_cues.drain(..) {
                    append_or_push_user_note(&mut self.history, cue, nudge_baseline_len);
                }
            }

            // Unified variable-length cycle guard (2-phase Nudge -> Stop with anti-sliding-window
            // cooldown, collapsed observation/scroll projection, and phase-aligned state revisit).
            let matched_cycle_id = active_cycle_identity(
                &cycle_records,
                total_no_change_streak,
                cycle_warning.as_ref(),
            );
            match detect_stuck_cycle(
                &cycle_records,
                total_no_change_streak,
                cycle_warning.as_ref(),
            ) {
                CycleDecision::Continue => {
                    if matched_cycle_id.is_none() {
                        cycle_warning = None;
                    }
                }
                CycleDecision::Nudge { period, reason } => {
                    if let Some(cid) = matched_cycle_id {
                        cycle_warning = Some((cid, cycle_records.len()));
                    }
                    adaptive_think_reason = Some("stuck_recovery");
                    retry_temperature = Some(0.2);
                    tracing::info!(
                        "agent cycle guard nudging on {}-step loop (reason={}, total_no_change_streak={})",
                        period,
                        reason,
                        total_no_change_streak
                    );
                    self.history.push(json!({
                        "role": "user",
                        "content": format!(
                            "SYSTEM CHECK: You have been repeating a {}-step action loop ({}) without making meaningful progress. STOP repeating this cycle — inspect the latest screen/state carefully and switch to a genuinely different strategy or tool, or report the blocker honestly to the user.",
                            period, reason
                        )
                    }));
                }
                CycleDecision::Stop { period, reason } => {
                    tracing::info!(
                        "agent cycle guard stopping turn on {}-step loop (reason={}, total_no_change_streak={}); synthesizing final reply",
                        period,
                        reason,
                        total_no_change_streak
                    );
                    stopped_by_repeat = true;
                    break 'agent_loop;
                }
            }
        }

        if final_reply.is_empty() && !steps.is_empty() && !cancel.is_cancelled() {
            let mut sum_hist = self.history.clone();
            let mut sum_prompt = String::from(
                "Based ONLY on the tool observations already collected above, answer the user's request concisely now without calling any more tools. If the latest verification output shows the requested change did NOT take effect or a step remained stuck, report that honestly instead of claiming success.",
            );
            let only_launch_app_action =
                launch_evidence.any_launch_succeeded && !non_launch_action_succeeded;
            let (launch_reused_existing, launch_focused_after) = launch_evidence.effective_state();
            if only_launch_app_action && launch_reused_existing != Some(false) {
                sum_prompt.push_str(
                    " Note: only launch_app succeeded in this turn and it did not confirm a newly created window (it reused an existing window or reuse status was unconfirmed); do NOT claim a new document, page, canvas, or tab was created.",
                );
            }
            sum_hist.push(json!({
                "role": "user",
                "content": sum_prompt
            }));
            let messages = kv.anchored_messages("agent", &sys, sum_hist.clone()).await;
            // Forced fallback summary must stay short and bounded so it never stalls 30s
            // inside an unbounded reasoning loop with no progress callback.
            let mut payload = json!({
                "model": cfg.model,
                "temperature": 0,
                "max_tokens": 512,
                "chat_template_kwargs": {"enable_thinking": false},
                "tools": tools,
                "tool_choice": "none",
                "messages": messages,
            });
            if let Some(k) = kv.lane_key(self.active_lane.lane_name()).await {
                payload["prompt_cache_key"] = Value::String(k);
            }
            let sum_res = match kv
                .complete_stream(&payload, Duration::from_secs(30), cancel.clone())
                .await
            {
                Ok(r) => Ok(r),
                Err(e) if count_live_screenshots(&sum_hist) > 1 => {
                    tracing::warn!(
                        "agent-summary hit engine error on multi-image history ({}); pruning screenshots and retrying once",
                        e
                    );
                    prune_stale_screenshots(&mut sum_hist, 1);
                    let retry_msgs = kv.anchored_messages("agent", &sys, sum_hist).await;
                    payload["messages"] = Value::Array(retry_msgs);
                    kv.complete_stream(&payload, Duration::from_secs(30), cancel.clone())
                        .await
                }
                Err(e) => Err(e),
            };
            if let Ok(res) = sum_res {
                calls += 1;
                telemetry.record_llm_call("agent-summary", calls, &res);
                let txt = res.content.trim().to_string();
                if !txt.is_empty() {
                    final_reply = if final_verify::check_unverified_creation(
                        prompt,
                        &txt,
                        only_launch_app_action,
                        launch_reused_existing,
                    )
                    .is_some()
                    {
                        tracing::warn!(
                            "agent forced fallback summary made unsupported creation claim; substituting honest fallback"
                        );
                        final_verify::honest_unverified_creation_fallback(
                            prompt,
                            launch_reused_existing,
                            launch_focused_after,
                        )
                    } else {
                        txt
                    };
                    self.history
                        .push(json!({"role": "assistant", "content": final_reply}));
                }
            }
        }

        if cancel.is_cancelled() {
            self.repair_interrupted_history();
            self.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
            return AgentRunResult {
                reply: if final_reply.is_empty() {
                    "已停止。".into()
                } else {
                    final_reply
                },
                calls,
                steps,
                metrics: snapshot_complex_metrics(
                    &tiered_router,
                    &recovery_advisor,
                    &subgoal_tracker,
                ),
                error: None,
            };
        }

        if final_reply.is_empty() {
            if stopped_by_repeat {
                final_reply = "多次重复同一操作且状态未变化，已停止本轮。".into();
            } else {
                final_reply = "已达到本轮桌面工具调用上限，请确认当前状态。".into();
            }
            self.reset();
        } else if !cancel.is_cancelled() && self.visual_dirty.is_none() && !turn_mutated_since_shot
        {
            // Single-point commit at clean exit: keep the latest verified live full-window shot
            // (or carry forward `prior_shot` on a clean non-mutating turn) only while its exact
            // `(msg_idx, part_idx)` slot in `self.history` still holds a live `image_url`.
            if let Some(cand) = latest_turn_shot.or(prior_shot) {
                if history_has_live_image_at(&self.history, cand.history_image) {
                    self.saved_window_shot = Some(cand);
                }
            }
        }
        kv.schedule_keepalive(cfg.model.clone(), 450);
        AgentRunResult {
            reply: final_reply,
            calls,
            steps,
            metrics: snapshot_complex_metrics(&tiered_router, &recovery_advisor, &subgoal_tracker),
            error: None,
        }
    }
}

const IMAGE_BUDGET_EQUIV_CHARS: usize = 1_800;
const CHARS_PER_EST_TOKEN: usize = 3;

const COMPACTED_CONTEXT_HEADER: &str = "[COMPACTED EARLIER CONTEXT";
const COMPACTED_SUMMARY_MAX_CHARS: usize = 1_600;

fn extract_compacted_snippet_lines(drained: &[Value]) -> (Vec<String>, usize) {
    let mut lines: Vec<String> = Vec::new();
    let mut omitted_imgs: usize = 0;

    for m in drained {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
        match role {
            "user" => {
                let mut text_parts: Vec<String> = Vec::new();
                if let Some(s) = m.get("content").and_then(|v| v.as_str()) {
                    if s.starts_with(COMPACTED_CONTEXT_HEADER) {
                        for ln in s.lines().skip(1) {
                            let t = ln.trim();
                            if t.starts_with("- ") {
                                lines.push(t.to_string());
                            }
                        }
                        continue;
                    }
                    text_parts.push(s.to_string());
                } else if let Some(arr) = m.get("content").and_then(|v| v.as_array()) {
                    for part in arr {
                        if part.get("type").and_then(|v| v.as_str()) == Some("image_url") {
                            omitted_imgs += 1;
                        } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            text_parts.push(t.to_string());
                        }
                    }
                }
                let joined = text_parts.join(" ");
                let cleaned: String = joined
                    .lines()
                    .map(str::trim)
                    .filter(|l| {
                        !l.is_empty()
                            && !l.starts_with("SYSTEM CHECK:")
                            && !l.starts_with("[LIVE SCREENSHOT")
                            && !l.starts_with("[MOTION FRAME")
                            && !l.starts_with("[Desktop context]")
                            && !l.starts_with("[Visible controls]")
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
                if !compact.is_empty() {
                    let clip: String = compact.chars().take(120).collect();
                    lines.push(format!("- user: {}", clip));
                }
            }
            "assistant" => {
                if let Some(s) = m.get("content").and_then(|v| v.as_str()) {
                    let t = s.trim();
                    if !t.is_empty()
                        && t != "Ready."
                        && t != "Acknowledged earlier context summary."
                    {
                        let compact = t.split_whitespace().collect::<Vec<_>>().join(" ");
                        let clip: String = compact.chars().take(120).collect();
                        lines.push(format!("- assistant: {}", clip));
                    }
                }
                if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                    let mut calls_desc: Vec<String> = Vec::new();
                    for tc in tcs.iter().take(4) {
                        let name = tc
                            .pointer("/function/name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool");
                        let detail = tc
                            .pointer("/function/arguments")
                            .and_then(|v| v.as_str())
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .and_then(|a| {
                                for k in ["path", "url", "name", "target", "command", "key"] {
                                    if let Some(sv) = a.get(k).and_then(|v| v.as_str()) {
                                        let trimmed = sv.trim();
                                        if !trimmed.is_empty() {
                                            let c: String = trimmed.chars().take(36).collect();
                                            return Some(format!("{}={}", k, c));
                                        }
                                    }
                                }
                                None
                            });
                        match detail {
                            Some(d) => calls_desc.push(format!("{}({})", name, d)),
                            None => calls_desc.push(name.to_string()),
                        }
                    }
                    if !calls_desc.is_empty() {
                        lines.push(format!("- actions: {}", calls_desc.join(", ")));
                    }
                }
            }
            _ => {}
        }
    }
    (lines, omitted_imgs)
}

fn build_compacted_summary_pair(drained: &[Value]) -> Option<[Value; 2]> {
    if drained.len() < 3 {
        return None;
    }
    let (all_lines, omitted_imgs) = extract_compacted_snippet_lines(drained);
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used_chars = 0usize;
    for line in all_lines.into_iter().rev() {
        let len = line.chars().count() + 1;
        if used_chars + len > COMPACTED_SUMMARY_MAX_CHARS && !kept_rev.is_empty() {
            break;
        }
        used_chars += len;
        kept_rev.push(line);
    }
    kept_rev.reverse();
    let img_note = if omitted_imgs > 0 {
        format!(", {} earlier screenshots omitted", omitted_imgs)
    } else {
        String::new()
    };
    let header = format!(
        "{} — {} earlier messages rolled over{}; recent turns follow verbatim]",
        COMPACTED_CONTEXT_HEADER,
        drained.len(),
        img_note
    );
    let body = if kept_rev.is_empty() {
        header
    } else {
        format!("{}\n{}", header, kept_rev.join("\n"))
    };
    Some([
        json!({"role": "user", "content": body}),
        json!({"role": "assistant", "content": "Acknowledged earlier context summary."}),
    ])
}

/// Compact an agent history vector in place: keep at most the last 16 messages
/// anchored on a user turn boundary (preserving a bounded `[COMPACTED EARLIER CONTEXT]`
/// summary pair when >= 3 older messages are rolled over), truncate verbose tool outputs,
/// strip prior-turn screenshots while keeping non-image user text, and shrink oversized
/// tool arguments.
pub(crate) fn sanitize_history_vec(history: &mut Vec<Value>) {
    if history.len() > 16 {
        let keep_from = history.len() - 16;
        let start = history[keep_from..]
            .iter()
            .position(|m| m["role"] == "user" && m["content"].is_string())
            .or_else(|| history[keep_from..].iter().position(|m| m["role"] == "user"))
            .map(|p| keep_from + p)
            .or_else(|| {
                history[..keep_from]
                    .iter()
                    .rposition(|m| m["role"] == "user")
            })
            .unwrap_or(0);
        if start > 0 {
            let drained: Vec<Value> = history.drain(..start).collect();
            if let Some([sum_u, sum_a]) = build_compacted_summary_pair(&drained) {
                history.insert(0, sum_a);
                history.insert(0, sum_u);
            }
        }
    }
    for m in history.iter_mut() {
        if m["role"] == "tool" {
            if let Some(s) = m["content"].as_str() {
                if s.chars().count() > 350 {
                    let clipped: String = s.chars().take(350).collect();
                    m["content"] = Value::String(format!(
                        "{}\n...[Prior turn observation truncated]",
                        clipped
                    ));
                }
            }
        } else if m["role"] == "user" {
            if let Some(arr) = m["content"].as_array() {
                let has_image = arr.iter().any(|p| p["type"] == "image_url");
                let has_audio = arr.iter().any(|p| p["type"] == "input_audio");
                if has_image || has_audio {
                    let kept_text: Vec<&str> = arr
                        .iter()
                        .filter(|p| p["type"] == "text")
                        .filter_map(|p| p["text"].as_str())
                        .filter(|t| {
                            !t.trim().is_empty()
                                && *t != "Screenshot attached."
                                && *t != "Here is the captured screenshot from the tool call above."
                        })
                        .collect();
                    let omitted = match (has_image, has_audio) {
                        (true, true) => "[Prior turn screenshot and audio omitted]",
                        (true, false) => "[Prior turn screenshot omitted]",
                        (false, true) => "[Prior turn audio omitted]",
                        (false, false) => "[Prior turn multimodal input omitted]",
                    };
                    let replacement = if kept_text.is_empty() {
                        omitted.to_string()
                    } else {
                        format!("{}\n{}", kept_text.join("\n"), omitted)
                    };
                    m["content"] = Value::String(replacement);
                }
            }
        } else if m["role"] == "assistant" {
            if let Some(tcs) = m.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                for tc in tcs {
                    if let Some(args) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                        if args.chars().count() > 1_000 {
                            let head: String = args.chars().take(240).collect();
                            if let Some(fobj) =
                                tc.get_mut("function").and_then(|v| v.as_object_mut())
                            {
                                fobj.insert(
                                    "arguments".into(),
                                    Value::String(json!({"_compacted": head}).to_string()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

fn count_any_images(history: &[Value]) -> usize {
    history
        .iter()
        .filter_map(|m| m.get("content").and_then(|c| c.as_array()))
        .map(|arr| {
            arr.iter()
                .filter(|p| p.get("type").and_then(|v| v.as_str()) == Some("image_url"))
                .count()
        })
        .sum()
}

/// Returns true only when `sanitize_history_vec` produced a meaningful shrinkage
/// (dropped messages, stripped images, or saved >= 256 est. tokens / >= 15% budget).
pub(crate) fn compaction_has_meaningful_reduction(before: &[Value], after: &[Value]) -> bool {
    if after == before {
        return false;
    }
    let dropped_msgs = after.len() < before.len();
    let stripped_imgs = count_any_images(after) < count_any_images(before);
    let before_chars = estimate_history_budget_chars(before);
    let after_chars = estimate_history_budget_chars(after);
    let saved_chars = before_chars.saturating_sub(after_chars);
    let saved_pct = saved_chars
        .saturating_mul(100)
        .checked_div(before_chars)
        .unwrap_or(0);
    dropped_msgs || stripped_imgs || saved_chars >= 768 || saved_pct >= 15
}

fn estimate_message_budget_chars(m: &Value) -> usize {
    let mut total = 32usize;
    if let Some(c) = m.get("content") {
        if let Some(s) = c.as_str() {
            total += s.len();
        } else if let Some(arr) = c.as_array() {
            for part in arr {
                if matches!(
                    part.get("type").and_then(|v| v.as_str()),
                    Some("image_url") | Some("input_audio")
                ) {
                    total += IMAGE_BUDGET_EQUIV_CHARS;
                } else if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    total += t.len();
                }
            }
        }
    }
    if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tcs {
            if let Some(n) = tc.pointer("/function/name").and_then(|v| v.as_str()) {
                total += n.len() + 24;
            }
            if let Some(a) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                total += a.len();
            }
        }
    }
    total
}

fn estimate_history_budget_chars(history: &[Value]) -> usize {
    history.iter().map(estimate_message_budget_chars).sum()
}

pub fn estimate_history_tokens(history: &[Value]) -> usize {
    estimate_history_budget_chars(history) / CHARS_PER_EST_TOKEN
}

fn civil_from_unix_days(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", year, m, d)
}

fn current_date_ymd() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    civil_from_unix_days(secs / 86_400)
}

fn control_has_live_state_tag(ctrl: &str) -> bool {
    let trimmed = ctrl.trim();
    if trimmed.to_ascii_lowercase().contains("value=") {
        return true;
    }
    if let Some(rest) = trimmed.strip_suffix(']') {
        if let Some(open) = rest.rfind('[') {
            return rest[open + 1..].split(',').any(|tok| {
                matches!(
                    tok.trim().to_ascii_lowercase().as_str(),
                    "selected"
                        | "unselected"
                        | "checked"
                        | "unchecked"
                        | "on"
                        | "off"
                        | "expanded"
                        | "collapsed"
                        | "pressed"
                        | "indeterminate"
                )
            });
        }
    }
    false
}

fn clicked_control_state_changed(prev: Option<&str>, cur: Option<&str>) -> bool {
    match (prev, cur) {
        (Some(p), Some(c)) => {
            p != c && (control_has_live_state_tag(p) || control_has_live_state_tag(c))
        }
        (None, Some(c)) => control_has_live_state_tag(c),
        _ => false,
    }
}

/// Universal consecutive-failure circuit breaker across ALL tools (GUI, file, shell, web, worker).
/// Keyed by `(tool_name, window_id, normalized_error_reason)` where volatile numbers/coordinates
/// are stripped so retrying slightly tweaked coordinates against the same blocker still trips.
#[derive(Debug, Default)]
struct ConsecutiveFailureGuard {
    last_key: Option<(String, String, String)>,
    streak: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FailureGuardAction {
    None,
    Nudge {
        tool_name: String,
        error_reason: String,
    },
    HardBreak {
        tool_name: String,
        error_reason: String,
    },
}

impl ConsecutiveFailureGuard {
    fn reset(&mut self) {
        self.last_key = None;
        self.streak = 0;
    }

    fn streak(&self) -> usize {
        self.streak
    }

    fn record_error(
        &mut self,
        tool_name: &str,
        window_id: &str,
        out_text: &str,
        parsed_receipt: Option<&Value>,
    ) -> FailureGuardAction {
        let raw_reason = extract_tool_error_reason(out_text, parsed_receipt);
        let norm_reason = normalize_error_reason(&raw_reason);
        let key = (
            tool_name.to_string(),
            window_id.to_string(),
            norm_reason,
        );
        if self.last_key.as_ref() == Some(&key) {
            self.streak += 1;
        } else {
            self.last_key = Some(key);
            self.streak = 1;
        }
        if self.streak >= 3 {
            FailureGuardAction::HardBreak {
                tool_name: tool_name.to_string(),
                error_reason: raw_reason,
            }
        } else if self.streak == 2 {
            FailureGuardAction::Nudge {
                tool_name: tool_name.to_string(),
                error_reason: raw_reason,
            }
        } else {
            FailureGuardAction::None
        }
    }
}

fn failure_guard_key(
    tool_name: &str,
    window_id: &str,
    out_text: &str,
    parsed_receipt: Option<&Value>,
) -> (String, String, String) {
    let raw_reason = extract_tool_error_reason(out_text, parsed_receipt);
    let norm_reason = normalize_error_reason(&raw_reason);
    (tool_name.to_string(), window_id.to_string(), norm_reason)
}

fn resolve_tool_error_window_id(
    args: Option<&Value>,
    receipt: Option<&Value>,
    fallback_wid: &str,
) -> String {
    receipt
        .and_then(|r| r.get("window_id").or_else(|| r.get("active_window_id")))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            args.and_then(|a| a.get("window_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(fallback_wid.trim())
        .to_string()
}

fn extract_tool_error_reason(out_text: &str, parsed_receipt: Option<&Value>) -> String {
    if let Some(v) = parsed_receipt {
        for field in ["error", "reason"] {
            if let Some(s) = v
                .get(field)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let first_line = s.lines().next().unwrap_or(s).trim();
                return first_line.chars().take(240).collect();
            }
        }
        if let Some(s) = v
            .get("stderr")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // Prefer the last non-empty stderr line (e.g. `ValueError: ...`) over generic
            // multi-line headers like `Traceback (most recent call last):`.
            let line = s
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or(s);
            return line.chars().take(240).collect();
        }
        if v.get("target_missing_in_crop").and_then(|x| x.as_bool()) == Some(true) {
            return "target_missing_in_crop".into();
        }
        if v.get("no_op").and_then(|x| x.as_bool()) == Some(true) {
            return "no_op".into();
        }
        if v.get("stale_duplicate_drag").and_then(|x| x.as_bool()) == Some(true) {
            return "stale_duplicate_drag".into();
        }
        if let Some(s) = v
            .get("hint")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let first_line = s.lines().next().unwrap_or(s).trim();
            return first_line.chars().take(240).collect();
        }
        if v.get("ok").and_then(|x| x.as_bool()) == Some(false) {
            return "tool_returned_ok_false".into();
        }
    }
    let trimmed = out_text.trim();
    let stripped = trimmed
        .strip_prefix("error:")
        .or_else(|| trimmed.strip_prefix("ERROR:"))
        .unwrap_or(trimmed)
        .trim();
    let first_line = stripped.lines().next().unwrap_or(stripped).trim();
    if first_line.is_empty() {
        "unknown_error".into()
    } else {
        first_line.chars().take(240).collect()
    }
}

/// Normalize an error string by lowercasing ASCII, collapsing whitespace, and replacing
/// standalone volatile numeric tokens (coordinates, screen pixels, window handles, stroke counts,
/// hex addresses) with `#` while keeping digits embedded inside identifiers (`b12`, `step1.py`).
fn normalize_error_reason(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len().min(180));
    let mut out_chars = 0usize;
    let mut i = 0usize;
    let mut prev_space = true;
    while i < chars.len() && out_chars < 180 {
        let ch = chars[i];
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                out_chars += 1;
                prev_space = true;
            }
            i += 1;
            continue;
        }
        let prev_is_ident = i > 0 && (chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
        let is_signed_num = ch == '-'
            && !prev_is_ident
            && i + 1 < chars.len()
            && chars[i + 1].is_ascii_digit();
        if (ch.is_ascii_digit() && !prev_is_ident) || is_signed_num {
            if is_signed_num {
                i += 1;
            }
            if i + 2 < chars.len()
                && chars[i] == '0'
                && matches!(chars[i + 1], 'x' | 'X')
                && chars[i + 2].is_ascii_hexdigit()
            {
                i += 2;
                while i < chars.len() && (chars[i].is_ascii_hexdigit() || chars[i] == '_') {
                    i += 1;
                }
            } else {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            if !out.ends_with('#') {
                out.push('#');
                out_chars += 1;
            }
            prev_space = false;
            continue;
        }
        out.push(ch.to_ascii_lowercase());
        out_chars += 1;
        prev_space = false;
        i += 1;
    }
    out.trim().to_string()
}

fn format_failure_guard_nudge(tool_name: &str, error_reason: &str) -> String {
    let reason = if error_reason == "tool_returned_ok_false" {
        "ok=false (operation failed without producing effect)"
    } else {
        error_reason
    };
    format!(
        "SYSTEM CHECK: `{}` has failed 2 times in a row with the same error: \"{}\". Do NOT blindly retry the same call — resolve the reported blocker first (e.g. focus the target window, avoid protected HUD/overlay coordinates, capture a fresh screenshot, or switch strategy/tool), or report the exact blocker clearly to the user.",
        tool_name, reason
    )
}

fn format_failure_guard_reply(tool_name: &str, error_reason: &str) -> String {
    if error_reason == "tool_returned_ok_false" {
        format!(
            "操作失败，已停止重试（`{}` 连续 3 次返回失败）。请检查目标窗口状态后重试。",
            tool_name
        )
    } else {
        format!(
            "操作失败，已停止重试（`{}` 连续 3 次失败：{}）。",
            tool_name, error_reason
        )
    }
}

/// Normalize idempotent single-step GUI actions (`click_point` and `act_control`) into a
/// canonical signature + human-readable label for the unconditional repeat breaker.
/// Explicitly excludes incremental/navigational actions (`send_keys`, `scroll`, `drag_point`, etc.)
/// so repeated arrow/backspace/tab stepping or scrolling is never misfired on.
fn normalize_idempotent_action_sig(
    tool_name: &str,
    args: Option<&Value>,
    receipt: Option<&Value>,
    fallback_wid: &str,
) -> Option<(String, String)> {
    let args = args?;
    match tool_name {
        "click_point" => {
            let btn = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left")
                .trim()
                .to_ascii_lowercase();
            let x = args.get("x").and_then(|v| v.as_i64()).or_else(|| {
                receipt
                    .and_then(|r| r.get("clicked"))
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_i64())
            })?;
            let y = args.get("y").and_then(|v| v.as_i64()).or_else(|| {
                receipt
                    .and_then(|r| r.get("clicked"))
                    .and_then(|c| c.as_array())
                    .and_then(|a| a.get(1))
                    .and_then(|v| v.as_i64())
            })?;
            let wid = receipt
                .and_then(|r| r.get("window_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    args.get("window_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(fallback_wid);
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let enter = args
                .get("press_enter")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let target = args
                .get("target")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let sig = format!(
                "click_point|w={}|b={}|xy={},{}|t={}|e={}",
                wid, btn, x, y, text, enter
            );
            let label = if !target.is_empty() {
                format!("click_point({}, {}, target=\"{}\")", x, y, target)
            } else {
                format!("click_point({}, {})", x, y)
            };
            Some((sig, label))
        }
        "act_control" => {
            let raw_key = args.get("key").and_then(|v| v.as_str())?;
            let key = guardrails::normalize_control_key(raw_key);
            if key.is_empty() {
                return None;
            }
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("invoke")
                .trim()
                .to_ascii_lowercase();
            let wid = args
                .get("window_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    receipt
                        .and_then(|r| r.get("active_window_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or(fallback_wid);
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let submit = args
                .get("submit")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let sig = format!(
                "act_control|w={}|k={}|a={}|t={}|s={}",
                wid, key, act, text, submit
            );
            let label = format!("act_control(key=\"{}\", action=\"{}\")", key, act);
            Some((sig, label))
        }
        _ => None,
    }
}

fn inspect_window_semantic_sig_with_wid(args: Option<&Value>, wid: &str) -> String {
    let filter = args
        .and_then(|a| a.get("filter"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    let include_text = args
        .and_then(|a| a.get("include_text"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    format!(
        "inspect_window|w={}|f={}|text={}",
        wid.trim(),
        filter,
        include_text
    )
}

/// Build a canonical semantic signature for `inspect_window` normalizing `window_id`,
/// `filter` (trimmed lowercase), and `include_text` (default `true`).
pub(crate) fn inspect_window_semantic_sig(args: Option<&Value>, fallback_wid: &str) -> String {
    let wid = args
        .and_then(|a| a.get("window_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_wid);
    inspect_window_semantic_sig_with_wid(args, wid)
}

fn tool_step_sig(tool_name: &str, raw_args: &str, fallback_wid: &str) -> String {
    if tool_name == "inspect_window" {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw_args) {
            return inspect_window_semantic_sig(Some(&parsed), fallback_wid);
        }
    } else if tool_name == "paste_text" {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw_args) {
            return canonical_paste_sig(&parsed, fallback_wid);
        }
    }
    format!("{}:{}", tool_name, raw_args)
}

fn is_filtered_inspect_zero_matches(out_text: &str) -> bool {
    let Some(meta_line) = out_text.lines().nth(1) else {
        return false;
    };
    if !meta_line.starts_with("elements=") {
        return false;
    }
    let mut has_zero_matches = false;
    let mut is_filtered = false;
    for tok in meta_line.split_whitespace() {
        if tok == "matches=0" {
            has_zero_matches = true;
        } else if tok == "filter_mode=element_substring" {
            is_filtered = true;
        }
    }
    has_zero_matches && is_filtered
}

fn inspect_window_output_wid(out_text: &str) -> &str {
    out_text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("window_id="))
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or("")
}

fn fnv1a_64_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn inspect_window_zero_match_target_wid(out_text: &str) -> Option<&str> {
    const PREFIX: &str =
        "No matching elements in the captured accessibility snapshot. Try inspect_window(window_id=\"";
    out_text.lines().skip(2).find_map(|line| {
        let rest = line.strip_prefix(PREFIX)?;
        let (wid, _) = rest.split_once("\", include_text=true)")?;
        (!wid.is_empty()).then_some(wid)
    })
}

/// Detect consecutive unchanged `inspect_window` repeat/oscillation loops (period-2 `A,B,A,B,A,B`,
/// period-3+ `A,B,C,D,A,B,C`, or shuffled unchanged revisits): once at least 6 consecutive
/// `inspect_window` calls have run, stop if each of the last 3 calls produced the exact same
/// output as the MOST RECENT prior call with the same semantic signature in this streak.
/// Genuinely distinct filters and changed/recovered outputs remain exempt.
fn detect_inspect_window_oscillation(
    recent: &std::collections::VecDeque<(String, String)>,
) -> bool {
    let m = recent.len();
    m >= 6
        && (m - 3..m).all(|i| {
            (0..i)
                .rev()
                .find(|&j| recent[j].0 == recent[i].0)
                .is_some_and(|j| recent[j].1 == recent[i].1)
        })
}

fn format_repeated_empty_inspect_nudge(
    include_vision: bool,
    explicit_window_id: Option<&str>,
) -> String {
    let target_wid = explicit_window_id.map(str::trim).filter(|s| !s.is_empty());
    let inspect_call = match target_wid {
        Some(wid) => format!("inspect_window(window_id=\"{}\", include_text=true)", wid),
        None => "inspect_window(include_text=true)".to_string(),
    };
    if include_vision {
        let shot_call = match target_wid {
            Some(wid) => format!("screenshot(window_id=\"{}\", full_screen=false)", wid),
            None => "screenshot(full_screen=false)".to_string(),
        };
        format!(
            "SYSTEM CHECK: Multiple filtered `inspect_window` queries returned `matches=0` on this window. Changing `filter` only checks individual elements exposed in the accessibility tree. Call `{}` without `filter` to read the captured controls and text, or call `{}` to inspect the window visually.",
            inspect_call, shot_call
        )
    } else {
        format!(
            "SYSTEM CHECK: Multiple filtered `inspect_window` queries returned `matches=0` on this window. Changing `filter` only checks individual elements exposed in the accessibility tree. Call `{}` without `filter` to read the captured controls and text, or scroll if the target content is offscreen.",
            inspect_call
        )
    }
}

fn is_parallel_readonly_tool(name: &str) -> bool {
    matches!(
        name,
        "list_dir"
            | "read_file"
            | "search_files"
            | "fetch_url"
            | "calc"
            | "list_windows"
            | "inspect_dom"
            | "recall_screen"
            | "highlight_screen"
    )
}

#[derive(Default)]
struct LaunchTurnEvidence {
    any_launch_succeeded: bool,
    fresh_windows: Vec<WindowInfo>,
    unresolved: Vec<(Option<WindowInfo>, Option<bool>, Option<bool>)>,
}

impl LaunchTurnEvidence {
    fn record(
        &mut self,
        launched: Option<&WindowInfo>,
        reused_existing: Option<bool>,
        focused_after: Option<bool>,
    ) {
        self.any_launch_succeeded = true;
        if reused_existing == Some(false) {
            if let Some(w) = launched {
                if !self.fresh_windows.iter().any(|fw| fw.same_identity(w)) {
                    self.fresh_windows.push(w.clone());
                }
            }
            return;
        }
        if let Some(w) = launched {
            if self.fresh_windows.iter().any(|fw| fw.same_identity(w)) {
                return;
            }
            if let Some(existing) = self
                .unresolved
                .iter_mut()
                .find(|(uw, _, _)| uw.as_ref().is_some_and(|u| u.same_identity(w)))
            {
                if existing.1.is_none() && reused_existing == Some(true) {
                    existing.1 = Some(true);
                }
                existing.2 = focused_after;
                return;
            }
            self.unresolved
                .push((Some(w.clone()), reused_existing, focused_after));
        } else {
            self.unresolved.push((None, reused_existing, focused_after));
        }
    }

    fn effective_state(&self) -> (Option<bool>, Option<bool>) {
        if !self.unresolved.is_empty() {
            let effective_reused = if self.unresolved.iter().any(|(_, r, _)| *r == Some(true)) {
                Some(true)
            } else {
                None
            };
            let effective_focused = if self.unresolved.iter().any(|(_, _, f)| *f == Some(false)) {
                Some(false)
            } else if self.unresolved.iter().all(|(_, _, f)| *f == Some(true)) {
                Some(true)
            } else {
                None
            };
            (effective_reused, effective_focused)
        } else if self.any_launch_succeeded {
            (Some(false), Some(true))
        } else {
            (None, None)
        }
    }
}

fn non_launch_action_tool_succeeded(
    tool_name: &str,
    is_err: bool,
    out_text: &str,
    receipt_val: Option<&Value>,
) -> bool {
    if is_err || tool_name == "launch_app" {
        return false;
    }
    if tool_name == "desktop_overlay" {
        return out_text.starts_with("已在桌面点击");
    }
    match receipt_val {
        Some(v) => {
            if v.get("cancelled_by_user").and_then(|x| x.as_bool()) == Some(true)
                || v.get("no_op").and_then(|x| x.as_bool()) == Some(true)
                || v.get("ok").and_then(|x| x.as_bool()) == Some(false)
            {
                return false;
            }
            v.get("ok").and_then(|x| x.as_bool()) == Some(true)
                || v.get("accepted").and_then(|x| x.as_bool()) == Some(true)
        }
        None => false,
    }
}

fn canonical_paste_sig(args: &Value, fallback_wid: &str) -> String {
    let wid = args
        .get("window_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_wid);
    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let submit = args
        .get("submit")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    format!("paste_text:wid={wid}:submit={submit}:text={text}")
}

fn is_visual_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "click_point"
            | "drag_point"
            | "draw_path"
            | "send_keys"
            | "paste_text"
            | "scroll"
            | "act_control"
            | "window_action"
            | "launch_app"
            | "delegate_worker"
            | "desktop_overlay"
            | "open_file"
            | "run_command"
    )
}

fn contains_compacted_image_placeholder(s: &str) -> bool {
    s.contains("[Prior turn screenshot omitted]")
        || s.contains("[Prior turn screenshot and audio omitted]")
        || s.contains("[Earlier screenshot omitted")
        || s.contains("[Earlier preview image compacted]")
}

fn history_has_image(history: &[Value]) -> bool {
    history.iter().any(|m| match m.get("content") {
        Some(Value::String(s)) => contains_compacted_image_placeholder(s),
        Some(Value::Array(arr)) => arr.iter().any(|p| {
            p.get("type").and_then(|t| t.as_str()) == Some("image_url")
                || (p.get("type").and_then(|t| t.as_str()) == Some("text")
                    && p.get("text")
                        .and_then(|t| t.as_str())
                        .map(contains_compacted_image_placeholder)
                        .unwrap_or(false))
        }),
        _ => false,
    })
}

pub(super) fn classify_visual_canvas_snap(
    snap: &UiaTreeSnapshot,
    win: Option<&WindowInfo>,
) -> (bool, bool) {
    let has_ctrls = has_substantive_controls_in_snap(snap);
    let has_doc_container = snap
        .elements
        .iter()
        .any(|e| e.kind == "Document" || e.inside_doc);
    let has_editable_doc = snap
        .elements
        .iter()
        .any(crate::grounding::surface::is_fillable_document);
    let doc_interactive_cnt = snap
        .elements
        .iter()
        .filter(|e| {
            if !e.enabled || e.password || !e.inside_doc {
                return false;
            }
            if e.kind == "Document" {
                return crate::grounding::surface::is_fillable_document(e);
            }
            e.invoke_pattern
                || e.select_pattern
                || e.value_writable
                || matches!(
                    e.kind.as_str(),
                    "Button"
                        | "Hyperlink"
                        | "Edit"
                        | "Slider"
                        | "MenuItem"
                        | "CheckBox"
                        | "RadioButton"
                )
        })
        .count();
    let win_rect: Option<[i32; 4]> = snap
        .bounds
        .split(',')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect::<Vec<_>>()
        .try_into()
        .ok()
        .filter(|r: &[i32; 4]| r[2] > r[0] && r[3] > r[1])
        .or_else(|| {
            win.and_then(|f| f.bounds.as_deref()).and_then(|b| {
                b.split(',')
                    .filter_map(|p| p.trim().parse::<i32>().ok())
                    .collect::<Vec<_>>()
                    .try_into()
                    .ok()
                    .filter(|r: &[i32; 4]| r[2] > r[0] && r[3] > r[1])
            })
        });
    let (win_w, win_h, top_chrome_cutoff_y) = match win_rect {
        Some([wl, wt, wr, wb]) => {
            let w = wr - wl;
            let h = wb - wt;
            (w, h, wt + (h * 18) / 100)
        }
        None => (0, 0, 0),
    };
    let viewport_interactive_cnt = snap
        .elements
        .iter()
        .filter(|e| {
            if !e.enabled || e.password {
                return false;
            }
            let is_ctrl = if e.kind == "Document" {
                crate::grounding::surface::is_fillable_document(e)
            } else {
                e.invoke_pattern
                    || e.select_pattern
                    || e.value_writable
                    || matches!(
                        e.kind.as_str(),
                        "Button"
                            | "Hyperlink"
                            | "Edit"
                            | "Slider"
                            | "MenuItem"
                            | "CheckBox"
                            | "RadioButton"
                            | "ListItem"
                            | "TreeItem"
                            | "DataItem"
                    )
            };
            let in_viewport = e
                .bounds
                .map(|b| (b[1] + b[3]) / 2 >= top_chrome_cutoff_y)
                .unwrap_or(true);
            is_ctrl && in_viewport
        })
        .count();
    let has_tabbed_toolbar = snap
        .elements
        .iter()
        .any(|e| matches!(e.kind.as_str(), "TabItem" | "ComboBox"));
    let tab_count = snap
        .elements
        .iter()
        .filter(|e| e.kind == "TabItem")
        .count();
    let is_doc_canvas_viewport =
        has_doc_container && doc_interactive_cnt == 0 && !has_editable_doc;
    let is_lazy_chrome_only_viewport = !has_doc_container
        && has_tabbed_toolbar
        && tab_count <= 1
        && win_w >= 400
        && win_h >= 360
        && viewport_interactive_cnt == 0;
    let is_visual_canvas_viewport = is_doc_canvas_viewport || is_lazy_chrome_only_viewport;
    (
        is_visual_canvas_viewport || !has_ctrls,
        is_visual_canvas_viewport,
    )
}

fn window_identity_changed(
    prev_win: Option<&WindowInfo>,
    prev_id: &str,
    cur_win: Option<&WindowInfo>,
    cur_id: &str,
) -> bool {
    match (prev_win, cur_win) {
        (Some(p), Some(c)) => !p.same_identity(c),
        _ => !prev_id.is_empty() && !cur_id.is_empty() && prev_id != cur_id,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompactGrayGrid {
    window_id: String,
    window_size: (i32, i32),
    capture_id: usize,
    pixels: Vec<u8>,
}

impl CompactGrayGrid {
    fn from_gray(
        window_id: String,
        window_size: (i32, i32),
        capture_id: usize,
        w: u32,
        h: u32,
        gray: &[u8],
    ) -> Option<Self> {
        let wu = w as usize;
        let hu = h as usize;
        if wu < 4 || hu < 4 || gray.len() != wu.saturating_mul(hu) {
            return None;
        }
        let mut pixels = Vec::with_capacity(GRID_LEN);
        for gy in 0..GRID_H {
            let y0 = (gy * hu) / GRID_H;
            let y1 = (((gy + 1) * hu) / GRID_H).max(y0 + 1).min(hu);
            for gx in 0..GRID_W {
                let x0 = (gx * wu) / GRID_W;
                let x1 = (((gx + 1) * wu) / GRID_W).max(x0 + 1).min(wu);
                let mut sum = 0u32;
                let mut cnt = 0u32;
                for y in y0..y1 {
                    let row = y * wu;
                    for x in x0..x1 {
                        sum += gray[row + x] as u32;
                        cnt += 1;
                    }
                }
                pixels.push(((sum + cnt / 2) / cnt.max(1)) as u8);
            }
        }
        Some(Self {
            window_id,
            window_size,
            capture_id,
            pixels,
        })
    }

    fn is_comparable(&self, other: &Self) -> bool {
        self.capture_id != other.capture_id
            && !self.window_id.is_empty()
            && self.window_id == other.window_id
            && self.window_size == other.window_size
            && self.pixels.len() == GRID_LEN
            && other.pixels.len() == GRID_LEN
    }

    fn is_near_identical(&self, other: &Self) -> bool {
        if !self.is_comparable(other) {
            return false;
        }
        let mut sum_diff = 0u64;
        let mut changed_cells = 0usize;
        let mut min_x = GRID_W;
        let mut max_x = 0usize;
        let mut min_y = GRID_H;
        let mut max_y = 0usize;
        for y in 0..GRID_H {
            let row = y * GRID_W;
            for x in 0..GRID_W {
                let d = self.pixels[row + x].abs_diff(other.pixels[row + x]);
                sum_diff += d as u64;
                if d >= 14 {
                    changed_cells += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        if changed_cells == 0 {
            return true;
        }
        let span_x = max_x - min_x + 1;
        let span_y = max_y - min_y + 1;
        let caret_only = changed_cells <= 4 && span_x <= 2 && span_y <= 3;
        if caret_only {
            return true;
        }
        let mad = (sum_diff as f32) / (GRID_LEN as f32);
        mad <= 2.5 && changed_cells < 16
    }
}

#[derive(Debug, Clone)]
struct CycleStepRecord {
    tool: String,
    semantic_sig: String,
    window_id: String,
    had_change: bool,
    ui_or_title_changed: bool,
    succeeded: bool,
    state_digest: Option<CompactGrayGrid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CycleDecision {
    Continue,
    Nudge { period: usize, reason: String },
    Stop { period: usize, reason: String },
}

fn window_size_from_info_or_gray(w: &WindowInfo, gray_w: u32, gray_h: u32) -> (i32, i32) {
    parse_window_bounds(w)
        .map(|wb| ((wb[2] - wb[0]).max(1), (wb[3] - wb[1]).max(1)))
        .unwrap_or((gray_w as i32, gray_h as i32))
}

fn window_size_from_receipt_or_gray(
    receipt: Option<&Value>,
    gray_w: u32,
    gray_h: u32,
) -> (i32, i32) {
    receipt
        .and_then(|r| r.get("window_size_px"))
        .and_then(|v| v.as_array())
        .and_then(|a| {
            let w = a.first()?.as_i64()? as i32;
            let h = a.get(1)?.as_i64()? as i32;
            (w > 0 && h > 0).then_some((w, h))
        })
        .unwrap_or((gray_w as i32, gray_h as i32))
}

fn resolve_cycle_window_id(
    args: Option<&Value>,
    receipt: Option<&Value>,
    fallback_wid: &str,
) -> String {
    receipt
        .and_then(|r| r.get("window_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            args.and_then(|a| a.get("window_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            receipt
                .and_then(|r| r.get("active_window_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(fallback_wid)
        .to_string()
}

fn canonical_json_string(v: &Value) -> String {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut out = String::from("{");
            for (i, (k, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(ks) = serde_json::to_string(k) {
                    out.push_str(&ks);
                }
                out.push(':');
                out.push_str(&canonical_json_string(val));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json_string(item));
            }
            out.push(']');
            out
        }
        _ => v.to_string(),
    }
}

/// Lightweight execution-semantic signature for cycle detection (separate from legacy `sig`).
/// Canonicalizes JSON key order, normalizes `act_control` keys and default args, normalizes
/// `scroll` window/direction/lines, and uses actual executed coordinates when available.
fn build_cycle_semantic_sig(
    tool: &str,
    args: Option<&Value>,
    receipt: Option<&Value>,
    wid: &str,
) -> String {
    match tool {
        "act_control" => {
            let key = args
                .and_then(|a| a.get("key"))
                .and_then(|v| v.as_str())
                .map(guardrails::normalize_control_key)
                .unwrap_or("");
            let act = args
                .and_then(|a| a.get("action"))
                .and_then(|v| v.as_str())
                .unwrap_or("invoke")
                .trim()
                .to_ascii_lowercase();
            let text = args
                .and_then(|a| a.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let submit = args
                .and_then(|a| a.get("submit"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            format!(
                "act_control|w={}|k={}|a={}|t={}|s={}",
                wid, key, act, text, submit
            )
        }
        "scroll" => {
            let dir = args
                .and_then(|a| a.get("direction"))
                .and_then(|v| v.as_str())
                .unwrap_or("down")
                .trim()
                .to_ascii_lowercase();
            let lines = args
                .and_then(|a| a.get("lines"))
                .and_then(|v| v.as_i64())
                .unwrap_or(4)
                .clamp(1, 15);
            format!("scroll|w={}|d={}|l={}", wid, dir, lines)
        }
        "click_point" => {
            let btn = args
                .and_then(|a| a.get("button"))
                .and_then(|v| v.as_str())
                .unwrap_or("left")
                .trim()
                .to_ascii_lowercase();
            let xy = receipt
                .and_then(|r| r.get("clicked"))
                .and_then(|c| c.as_array())
                .and_then(|a| Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?)))
                .or_else(|| {
                    Some((
                        args?.get("x")?.as_i64()?,
                        args?.get("y")?.as_i64()?,
                    ))
                });
            let text = args
                .and_then(|a| a.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let enter = args
                .and_then(|a| a.get("press_enter"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Some((x, y)) = xy {
                format!(
                    "click_point|w={}|b={}|xy={},{}|t={}|e={}",
                    wid, btn, x, y, text, enter
                )
            } else {
                format!(
                    "click_point|w={}|{}",
                    wid,
                    args.map(canonical_json_string).unwrap_or_default()
                )
            }
        }
        "drag_point" => {
            let from_xy = receipt
                .and_then(|r| r.get("from"))
                .and_then(|c| c.as_array())
                .and_then(|a| Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?)))
                .or_else(|| {
                    Some((
                        args?.get("from_x")?.as_i64()?,
                        args?.get("from_y")?.as_i64()?,
                    ))
                });
            let to_xy = receipt
                .and_then(|r| r.get("to"))
                .and_then(|c| c.as_array())
                .and_then(|a| Some((a.first()?.as_i64()?, a.get(1)?.as_i64()?)))
                .or_else(|| {
                    Some((
                        args?.get("to_x")?.as_i64()?,
                        args?.get("to_y")?.as_i64()?,
                    ))
                });
            if let (Some((fx, fy)), Some((tx, ty))) = (from_xy, to_xy) {
                format!("drag_point|w={}|from={},{}|to={},{}", wid, fx, fy, tx, ty)
            } else {
                format!(
                    "drag_point|w={}|{}",
                    wid,
                    args.map(canonical_json_string).unwrap_or_default()
                )
            }
        }
        "screenshot" => {
            let fs = args
                .and_then(|a| a.get("full_screen"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let som = args
                .and_then(|a| a.get("annotate_candidates"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let reg = args
                .and_then(|a| a.get("region"))
                .map(canonical_json_string)
                .unwrap_or_default();
            let eff_wid = if fs { "*" } else { wid };
            format!("screenshot|w={}|fs={}|reg={}|som={}", eff_wid, fs, reg, som)
        }
        "inspect_window" => inspect_window_semantic_sig_with_wid(args, wid),
        "paste_text" => args
            .map(|a| canonical_paste_sig(a, wid))
            .unwrap_or_else(|| format!("paste_text:wid={wid}")),
        _ => format!(
            "{}|w={}|{}",
            tool,
            wid,
            args.map(canonical_json_string).unwrap_or_default()
        ),
    }
}

fn is_cycle_observation_tool(name: &str) -> bool {
    matches!(
        name,
        "screenshot" | "inspect_window" | "inspect_dom" | "zoom_region" | "list_windows"
    )
}

fn is_primitive_period(items: &[&str]) -> bool {
    let k = items.len();
    if k < 2 || items.iter().all(|&s| s == items[0]) {
        return false;
    }
    for d in 1..=(k / 2) {
        if k.is_multiple_of(d) && (d..k).all(|i| items[i] == items[i % d]) {
            return false;
        }
    }
    true
}

fn canonical_cycle_identity(prefix: &str, items: &[&str]) -> String {
    let k = items.len();
    if k == 0 {
        return format!("{}:k=0", prefix);
    }
    let mut best_rot = 0usize;
    for r in 1..k {
        for offset in 0..k {
            let a = items[(r + offset) % k];
            let b = items[(best_rot + offset) % k];
            if a != b {
                if a < b {
                    best_rot = r;
                }
                break;
            }
        }
    }
    let mut out = format!("{}:k={}:", prefix, k);
    for offset in 0..k {
        if offset > 0 {
            out.push_str(" -> ");
        }
        out.push_str(items[(best_rot + offset) % k]);
    }
    out
}

struct ProjectedOp<'a> {
    start_idx: usize,
    tool: &'a str,
    key: String,
    had_change: bool,
    ui_or_title_changed: bool,
    state_digest: Option<&'a CompactGrayGrid>,
}

struct CycleCandidate {
    identity: String,
    period: usize,
    new_units_since_warn: usize,
    strong_stagnation: bool,
    reason: String,
}

fn assess_cycle_candidate(
    layer_tag: &str,
    is_exact: bool,
    tail: &[ProjectedOp<'_>],
    k: usize,
    reps: usize,
    total_no_change_streak: usize,
    warned_at: Option<usize>,
) -> Option<CycleCandidate> {
    let latest = &tail[(reps - 1) * k..];

    let mut has_state_revisit = false;
    let mut any_phase_visual_diff = false;
    for phase in 0..k {
        let Some(d_last) = tail[(reps - 1) * k + phase].state_digest else {
            continue;
        };
        for r in 0..(reps - 1) {
            if let Some(d_prev) = tail[r * k + phase].state_digest {
                if d_prev.is_near_identical(d_last) {
                    has_state_revisit = true;
                    break;
                }
            }
        }
        if let Some(d_prev) = tail[(reps - 2) * k + phase].state_digest {
            if d_prev.is_comparable(d_last) && !d_prev.is_near_identical(d_last) {
                any_phase_visual_diff = true;
            }
        }
    }
    let has_verified_visual_progress = !has_state_revisit && any_phase_visual_diff;
    let latest_ui_or_title_progress = latest.iter().any(|op| op.ui_or_title_changed);

    let mut has_mutating = false;
    let mut all_mutating_changed = true;
    let mut any_mutating_changed = false;
    for op in latest {
        if !is_cycle_observation_tool(op.tool) {
            has_mutating = true;
            if op.had_change {
                any_mutating_changed = true;
            } else {
                all_mutating_changed = false;
            }
        }
    }

    // Legitimate unidirectional multi-page reading (e.g. screenshot -> scroll down x10)
    // where scrolling still moves the viewport and frames are not revisiting MUST NEVER trigger.
    let mut scroll_dir_key: Option<&str> = None;
    let mut only_obs_and_unidir_scroll = true;
    for op in latest {
        if is_cycle_observation_tool(op.tool) {
            continue;
        }
        if op.tool == "scroll" {
            let dir_key = op
                .key
                .rsplit_once("|l=")
                .map(|(prefix, _)| prefix)
                .unwrap_or(op.key.as_str());
            if let Some(prev) = scroll_dir_key {
                if prev != dir_key {
                    only_obs_and_unidir_scroll = false;
                    break;
                }
            } else {
                scroll_dir_key = Some(dir_key);
            }
        } else {
            only_obs_and_unidir_scroll = false;
            break;
        }
    }
    if only_obs_and_unidir_scroll
        && scroll_dir_key.is_some()
        && all_mutating_changed
        && !has_state_revisit
    {
        return None;
    }

    // Legitimate repeated verified `paste_text` form fills (e.g. `paste_text("x") -> Tab`
    // across distinct fields where each paste produced verified progress — note an unmeasured
    // intermediate `Tab` may bump `total_no_change_streak` up to `k - 1`) MUST NOT trigger,
    // while undo/erase loops (`paste_text("x") -> Ctrl+Z/Backspace/Delete`) are NOT exempted.
    let paste_cycle_has_undo = latest.iter().any(|op| {
        op.tool == "send_keys" && {
            let low = op.key.to_ascii_lowercase();
            let has_ctrl = low.contains("ctrl") || low.contains("control");
            (has_ctrl && (low.contains("\"z\"") || low.contains("\"x\"")))
                || low.contains("ctrl+z")
                || low.contains("control+z")
                || low.contains("ctrl+x")
                || low.contains("control+x")
                || low.contains("\"backspace\"")
                || low.contains("\"bs\"")
                || low.contains("\"bksp\"")
                || low.contains("\"back_space\"")
                || low.contains("\"delete\"")
                || low.contains("\"del\"")
        }
    });
    let paste_cycle_verified = latest.iter().any(|op| op.tool == "paste_text")
        && latest
            .iter()
            .filter(|op| op.tool == "paste_text")
            .all(|op| op.had_change)
        && !paste_cycle_has_undo
        && !has_state_revisit
        && total_no_change_streak < k;
    if paste_cycle_verified {
        return None;
    }

    // Legitimate changing pages/states verified by distinct non-identical phase captures.
    if has_verified_visual_progress
        && !has_state_revisit
        && has_mutating
        && any_mutating_changed
        && total_no_change_streak == 0
    {
        return None;
    }

    let revisit_stagnation = has_state_revisit && !latest_ui_or_title_progress;
    let streak_stagnation = total_no_change_streak >= 3;
    let exact_short_no_progress = is_exact
        && k <= 3
        && reps >= 3
        && !has_verified_visual_progress
        && !latest_ui_or_title_progress;
    let strong_stagnation = revisit_stagnation || streak_stagnation || exact_short_no_progress;

    let period_keys: Vec<&str> = latest.iter().map(|op| op.key.as_str()).collect();
    let identity = canonical_cycle_identity(layer_tag, &period_keys);
    let new_units_since_warn = warned_at
        .map(|wa| tail.iter().filter(|op| op.start_idx >= wa).count())
        .unwrap_or(0);

    let reason = if revisit_stagnation {
        if is_exact {
            "exact_cycle_state_revisit".to_string()
        } else {
            "collapsed_cycle_state_revisit".to_string()
        }
    } else if streak_stagnation {
        if is_exact {
            format!("exact_cycle_no_change({})", total_no_change_streak)
        } else {
            format!("collapsed_cycle_no_change({})", total_no_change_streak)
        }
    } else if exact_short_no_progress {
        "exact_short_cycle_no_progress".to_string()
    } else if is_exact {
        "exact_cycle_detected".to_string()
    } else {
        "collapsed_cycle_detected".to_string()
    };

    Some(CycleCandidate {
        identity,
        period: k,
        new_units_since_warn,
        strong_stagnation,
        reason,
    })
}

fn find_layer1_candidate(
    records: &[CycleStepRecord],
    total_no_change_streak: usize,
    warned_at: Option<usize>,
) -> Option<CycleCandidate> {
    let ops: Vec<ProjectedOp<'_>> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.succeeded)
        .map(|(idx, r)| ProjectedOp {
            start_idx: idx,
            tool: r.tool.as_str(),
            key: r.semantic_sig.clone(),
            had_change: r.had_change,
            ui_or_title_changed: r.ui_or_title_changed,
            state_digest: r.state_digest.as_ref(),
        })
        .collect();
    let n = ops.len();
    for k in 2..=6 {
        let reps = if k <= 3 { 3 } else { 2 };
        let need = k * reps;
        if n < need {
            continue;
        }
        let tail = &ops[n - need..];
        let matches = (0..k)
            .all(|i| (1..reps).all(|r| tail[i].key == tail[r * k + i].key));
        if !matches {
            continue;
        }
        let period_keys: Vec<&str> = (0..k).map(|i| tail[i].key.as_str()).collect();
        if !is_primitive_period(&period_keys) {
            continue;
        }
        if let Some(cand) = assess_cycle_candidate(
            "exact",
            true,
            tail,
            k,
            reps,
            total_no_change_streak,
            warned_at,
        ) {
            return Some(cand);
        }
    }
    None
}

fn find_layer2_candidate(
    records: &[CycleStepRecord],
    total_no_change_streak: usize,
    warned_at: Option<usize>,
) -> Option<CycleCandidate> {
    let mut ops: Vec<ProjectedOp<'_>> = Vec::new();
    for (idx, r) in records.iter().enumerate() {
        if !r.succeeded {
            continue;
        }
        if is_cycle_observation_tool(&r.tool) {
            if let Some(last) = ops.last_mut() {
                if r.state_digest.is_some() {
                    last.state_digest = r.state_digest.as_ref();
                }
            }
            continue;
        }
        let key = if r.tool == "scroll" {
            format!("scroll|w={}", r.window_id)
        } else {
            r.semantic_sig.clone()
        };
        if r.tool == "scroll" {
            if let Some(last) = ops.last_mut() {
                if last.tool == "scroll" && last.key == key {
                    last.had_change |= r.had_change;
                    last.ui_or_title_changed |= r.ui_or_title_changed;
                    if r.state_digest.is_some() {
                        last.state_digest = r.state_digest.as_ref();
                    }
                    continue;
                }
            }
        }
        ops.push(ProjectedOp {
            start_idx: idx,
            tool: r.tool.as_str(),
            key,
            had_change: r.had_change,
            ui_or_title_changed: r.ui_or_title_changed,
            state_digest: r.state_digest.as_ref(),
        });
    }
    let n = ops.len();
    for k in 2..=4 {
        let reps = 3;
        let need = k * reps;
        if n < need {
            continue;
        }
        let tail = &ops[n - need..];
        let matches = (0..k)
            .all(|i| (1..reps).all(|r| tail[i].key == tail[r * k + i].key));
        if !matches {
            continue;
        }
        let period_keys: Vec<&str> = (0..k).map(|i| tail[i].key.as_str()).collect();
        if !is_primitive_period(&period_keys) {
            continue;
        }
        if let Some(cand) = assess_cycle_candidate(
            "proj",
            false,
            tail,
            k,
            reps,
            total_no_change_streak,
            warned_at,
        ) {
            return Some(cand);
        }
    }
    None
}

/// Detect unchanged trailing alternating `scroll <-> inspect_window` loops (constant,
/// alternating, 3+-filter periodic such as A,B,C,A,B,C, or shuffled unchanged revisits)
/// while keeping changing/recovered inspection outputs exempt.
fn detect_stuck_scroll_inspect_cycle(records: &[CycleStepRecord]) -> bool {
    let ops: Vec<&CycleStepRecord> = records.iter().filter(|r| r.succeeded).collect();
    let n = ops.len();
    if n < 10 {
        return false;
    }
    let is_scroll_inspect_pair = (ops[n - 1].tool == "scroll"
        && ops[n - 2].tool == "inspect_window")
        || (ops[n - 1].tool == "inspect_window" && ops[n - 2].tool == "scroll");
    if !is_scroll_inspect_pair {
        return false;
    }
    let scroll_name_cycle = ops[n - 10].tool == ops[n - 8].tool
        && ops[n - 8].tool == ops[n - 6].tool
        && ops[n - 6].tool == ops[n - 4].tool
        && ops[n - 4].tool == ops[n - 2].tool
        && ops[n - 9].tool == ops[n - 7].tool
        && ops[n - 7].tool == ops[n - 5].tool
        && ops[n - 5].tool == ops[n - 3].tool
        && ops[n - 3].tool == ops[n - 1].tool;
    if !scroll_name_cycle {
        return false;
    }
    let mut start = n - 10;
    while start >= 2
        && ops[start - 2].tool == ops[start].tool
        && ops[start - 1].tool == ops[start + 1].tool
    {
        start -= 2;
    }
    if start >= 1 && ops[start - 1].tool == ops[start + 1].tool {
        start -= 1;
    }
    let inspect_pairs: Vec<(&str, &str)> = (start..n)
        .filter(|&i| ops[i].tool == "inspect_window")
        .map(|i| {
            ops[i]
                .semantic_sig
                .rsplit_once("|out=")
                .filter(|(_, h)| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .unwrap_or((ops[i].semantic_sig.as_str(), ""))
        })
        .collect();
    let m = inspect_pairs.len();
    let same_unchanged = m >= 3
        && inspect_pairs[m - 1] == inspect_pairs[m - 2]
        && inspect_pairs[m - 2] == inspect_pairs[m - 3];
    let repeated_unchanged = m >= 5
        && (m - 3..m).all(|i| {
            (0..i)
                .rev()
                .find(|&j| inspect_pairs[j].0 == inspect_pairs[i].0)
                .is_some_and(|j| inspect_pairs[j].1 == inspect_pairs[i].1)
        });
    same_unchanged || repeated_unchanged
}

fn find_cycle_candidate(
    records: &[CycleStepRecord],
    total_no_change_streak: usize,
    cycle_warning: Option<&(String, usize)>,
) -> Option<CycleCandidate> {
    let warned_at = cycle_warning.map(|(_, step)| *step);
    let l1 = find_layer1_candidate(records, total_no_change_streak, warned_at);
    let l2 = find_layer2_candidate(records, total_no_change_streak, warned_at);
    if let (Some((warn_id, _)), Some(ref c2)) = (cycle_warning, &l2) {
        if c2.identity == *warn_id
            && l1.as_ref().is_none_or(|c1| c1.identity != *warn_id)
        {
            return l2;
        }
    }
    l1.or(l2)
}

fn active_cycle_identity(
    records: &[CycleStepRecord],
    total_no_change_streak: usize,
    cycle_warning: Option<&(String, usize)>,
) -> Option<String> {
    if records.last().is_none_or(|r| !r.succeeded) {
        return cycle_warning.map(|(id, _)| id.clone());
    }
    find_cycle_candidate(records, total_no_change_streak, cycle_warning).map(|c| c.identity)
}

/// Unified variable-length cycle guard:
/// - Layer 1: exact semantic cycles (`k = 2..=6`, 3x for `k <= 3`, 2x for `k = 4..=6`).
/// - Layer 2: collapsed projection skipping pure read-only observations and merging
///   consecutive same-window scrolls (`k = 2..=4`, 3x).
/// - Layer 3: progress & phase-aligned state revisit gate with 2-phase `Nudge -> Stop`
///   and anti-sliding-window full-cycle cooldown.
fn detect_stuck_cycle(
    records: &[CycleStepRecord],
    total_no_change_streak: usize,
    cycle_warning: Option<&(String, usize)>,
) -> CycleDecision {
    if records.last().is_none_or(|r| !r.succeeded) {
        return CycleDecision::Continue;
    }
    let Some(cand) = find_cycle_candidate(records, total_no_change_streak, cycle_warning) else {
        return CycleDecision::Continue;
    };
    if let Some((warn_id, _)) = cycle_warning {
        if *warn_id == cand.identity {
            if cand.new_units_since_warn < cand.period {
                return CycleDecision::Continue;
            }
            if cand.strong_stagnation {
                return CycleDecision::Stop {
                    period: cand.period,
                    reason: cand.reason,
                };
            }
            return CycleDecision::Continue;
        }
    }
    CycleDecision::Nudge {
        period: cand.period,
        reason: cand.reason,
    }
}

fn friendly_stream_tool_label(name: &str) -> &'static str {
    match name {
        "write_file" => "文件内容",
        "edit_file" => "局部修改",
        "move_file" => "移动归档",
        "calc" => "数值计算",
        "run_command" => "终端脚本",
        "delegate_worker" => "深度任务指令",
        "read_file" => "读取参数",
        "search_files" => "检索条件",
        "preview_doc" => "文档预览",
        "draw_path" => "绘制路径",
        _ => "工具参数",
    }
}

/// Returns true when `(x, y)` matches an already-known UIA control's global `@(cx,cy)`
/// coordinate so `remap_out_of_region_local_coords` never warps an intentional click on a
/// toolbar/ribbon button outside the active zoomed canvas region.
fn point_matches_known_control(
    ctrl_map: &std::collections::BTreeMap<String, String>,
    x: i32,
    y: i32,
) -> bool {
    for row in ctrl_map.values() {
        if let Some(at_pos) = row.rfind("@(") {
            let tail = &row[at_pos + 2..];
            if let Some(end) = tail.find(')') {
                if let Some((xs, ys)) = tail[..end].split_once(',') {
                    if let (Ok(cx), Ok(cy)) = (xs.trim().parse::<i32>(), ys.trim().parse::<i32>()) {
                        if (x - cx).abs() <= 28 && (y - cy).abs() <= 28 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Safety guard for `screenshot(region=[rx1, ry1, rx2, ry2])`: VLMs pretrained on image-relative
/// `0..1000` coordinates occasionally emit local crop coordinates (e.g. `x=830` inside a
/// `[250..750]` crop instead of global `x=665`). Whenever a coordinate falls strictly outside the
/// active cropped region (`< lo - 15` or `> hi + 15`), project it cleanly back into global
/// `0..1000` window coordinates.
fn remap_out_of_region_local_coords(args: &mut Value, reg: [i32; 4]) {
    let [rx1, ry1, rx2, ry2] = reg;
    let map_axis = |v: i32, lo: i32, hi: i32| -> i32 {
        (lo as f64 + (v.clamp(0, 1000) as f64 * (hi - lo) as f64) / 1000.0)
            .round()
            .clamp(1.0, 999.0) as i32
    };
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    if let Some(x) = obj.get("x").and_then(|v| v.as_i64()).map(|v| v as i32) {
        if x < rx1 - 15 || x > rx2 + 15 {
            let gx = map_axis(x, rx1, rx2);
            tracing::info!(
                "remapped out-of-region click x={} -> global {} (region X={}..{})",
                x,
                gx,
                rx1,
                rx2
            );
            obj.insert("x".into(), json!(gx));
        }
    }
    if let Some(y) = obj.get("y").and_then(|v| v.as_i64()).map(|v| v as i32) {
        if y < ry1 - 15 || y > ry2 + 15 {
            let gy = map_axis(y, ry1, ry2);
            tracing::info!(
                "remapped out-of-region click y={} -> global {} (region Y={}..{})",
                y,
                gy,
                ry1,
                ry2
            );
            obj.insert("y".into(), json!(gy));
        }
    }
    if let Some(fx) = obj.get("from_x").and_then(|v| v.as_i64()).map(|v| v as i32) {
        if fx < rx1 - 15 || fx > rx2 + 15 {
            let gfx = map_axis(fx, rx1, rx2);
            tracing::info!(
                "remapped out-of-region drag from_x={} -> global {} (region X={}..{})",
                fx,
                gfx,
                rx1,
                rx2
            );
            obj.insert("from_x".into(), json!(gfx));
            if let Some(tx) = obj.get("to_x").and_then(|v| v.as_i64()).map(|v| v as i32) {
                if tx < rx1 - 15 || tx > rx2 + 15 || (tx - fx).abs() <= 5 {
                    let gtx = map_axis(tx, rx1, rx2);
                    obj.insert("to_x".into(), json!(gtx));
                }
            }
        }
    }
    if let Some(fy) = obj.get("from_y").and_then(|v| v.as_i64()).map(|v| v as i32) {
        if fy < ry1 - 15 || fy > ry2 + 15 {
            let gfy = map_axis(fy, ry1, ry2);
            tracing::info!(
                "remapped out-of-region drag from_y={} -> global {} (region Y={}..{})",
                fy,
                gfy,
                ry1,
                ry2
            );
            obj.insert("from_y".into(), json!(gfy));
            if let Some(ty) = obj.get("to_y").and_then(|v| v.as_i64()).map(|v| v as i32) {
                if ty < ry1 - 15 || ty > ry2 + 15 || (ty - fy).abs() <= 5 {
                    let gty = map_axis(ty, ry1, ry2);
                    obj.insert("to_y".into(), json!(gty));
                }
            }
        }
    }
}

fn is_live_screenshot_msg(m: &Value) -> bool {
    if m["role"] != "user" {
        return false;
    }
    let Some(arr) = m["content"].as_array() else {
        return false;
    };
    if !arr.iter().any(|p| p["type"] == "image_url") {
        return false;
    }
    arr.iter().any(|p| {
        p["type"] == "text"
            && p["text"]
                .as_str()
                .map(|t| {
                    t.contains("[LIVE SCREENSHOT")
                        || t.contains("[LIVE HD REGION ZOOM")
                        || t.contains("Here is the captured screenshot")
                        || t.contains("live screenshot")
                })
                .unwrap_or(false)
    })
}

fn count_live_screenshots(history: &[Value]) -> usize {
    history.iter().filter(|m| is_live_screenshot_msg(m)).count()
}

fn prune_stale_screenshots(history: &mut [Value], keep_latest: usize) {
    let shot_indices: Vec<usize> = history
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| is_live_screenshot_msg(m).then_some(idx))
        .collect();
    let drop_n = shot_indices.len().saturating_sub(keep_latest);
    for &idx in &shot_indices[..drop_n] {
        let kept_text: Vec<String> = history[idx]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .filter(|t| {
                let s = t.trim();
                !s.is_empty()
                    && !s.starts_with("[LIVE SCREENSHOT")
                    && !s.starts_with("[LIVE HD REGION ZOOM")
                    && s != "Here is the captured screenshot from the tool call above."
            })
            .map(|s| s.to_string())
            .collect();
        let replacement = if kept_text.is_empty() {
            "[Earlier screenshot omitted — inspect ONLY the latest live screenshot below]"
                .to_string()
        } else {
            format!(
                "{}\n[Earlier screenshot omitted — inspect ONLY the latest live screenshot below]",
                kept_text.join("\n")
            )
        };
        history[idx]["content"] = Value::String(replacement);
    }
}

fn compact_older_turn_payloads(history: &mut [Value], keep_tail: usize) {
    let cutoff = history.len().saturating_sub(keep_tail);
    for m in &mut history[..cutoff] {
        if m["role"] == "tool" {
            if let Some(s) = m["content"].as_str() {
                if s.chars().count() > 500 {
                    let head: String = s.chars().take(500).collect();
                    m["content"] = Value::String(format!("{}...[earlier output compacted]", head));
                }
            }
        } else if m["role"] == "user" {
            if let Some(arr) = m["content"].as_array() {
                if arr.iter().any(|p| p["type"] == "image_url") {
                    let kept_text: Vec<&str> = arr
                        .iter()
                        .filter(|p| p["type"] == "text")
                        .filter_map(|p| p["text"].as_str())
                        .filter(|t| {
                            !t.trim().is_empty()
                                && *t != "Screenshot attached."
                                && *t != "Here is the captured screenshot from the tool call above."
                        })
                        .collect();
                    let replacement = if kept_text.is_empty() {
                        "[Earlier preview image compacted]".to_string()
                    } else {
                        format!(
                            "{}\n[Earlier preview image compacted]",
                            kept_text.join("\n")
                        )
                    };
                    m["content"] = Value::String(replacement);
                }
            }
        } else if m["role"] == "assistant" {
            if let Some(tcs) = m.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                for tc in tcs {
                    if let Some(args) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                        if args.chars().count() > 500 {
                            let head: String = args.chars().take(240).collect();
                            if let Some(fobj) =
                                tc.get_mut("function").and_then(|v| v.as_object_mut())
                            {
                                fobj.insert(
                                    "arguments".into(),
                                    Value::String(json!({"_compacted": head}).to_string()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

fn describe_agent_tool_step(name: &str, args: &Value) -> (crate::types::ActivityKind, String) {
    use crate::types::ActivityKind;
    let clip = |s: &str, max: usize| -> String {
        let mut out: String = s.chars().take(max).collect();
        if s.chars().count() > max {
            out.push('…');
        }
        out
    };
    match name {
        "list_windows" => (ActivityKind::Observe, "查看打开的桌面窗口".into()),
        "zoom_region" => (ActivityKind::Observe, "局部 1:1 放大观察坐标…".into()),
        "inspect_window" => {
            if let Some(flt) = args
                .get("filter")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                (
                    ActivityKind::Observe,
                    format!("检索窗口控件 · {}", clip(flt, 18)),
                )
            } else {
                (ActivityKind::Observe, "读取窗口控件与文本".into())
            }
        }
        "inspect_dom" => {
            if let Some(flt) = args
                .get("filter")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                (
                    ActivityKind::Observe,
                    format!("读取网页 DOM 布局 · {}", clip(flt, 18)),
                )
            } else {
                (ActivityKind::Observe, "读取网页 DOM 布局与坐标".into())
            }
        }
        "screenshot" => {
            let full = args
                .get("full_screen")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let has_region = args
                .get("region")
                .and_then(|v| v.as_array())
                .map(|a| a.len() == 4)
                .unwrap_or(false);
            (
                ActivityKind::Observe,
                if full {
                    "截取全屏画面".into()
                } else if has_region {
                    "高清局部放大核对对齐".into()
                } else {
                    "截取当前窗口画面".into()
                },
            )
        }
        "act_control" => {
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("click");
            let txt = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let desc = match act {
                "fill" if !txt.is_empty() => format!("填写输入框 · 「{}」", clip(txt, 18)),
                "select" => "切换选中项".into(),
                _ => "点击界面控件".into(),
            };
            (ActivityKind::Action, desc)
        }
        "click_point" => {
            let x = args.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
            let y = args.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
            let btn = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left");
            let verb = match btn {
                "right" => "右键点击",
                "double" => "双击坐标",
                _ => "视觉点击",
            };
            (ActivityKind::Action, format!("{} · ({}, {})", verb, x, y))
        }
        "drag_point" => {
            let fx = args.get("from_x").and_then(|v| v.as_i64()).unwrap_or(0);
            let fy = args.get("from_y").and_then(|v| v.as_i64()).unwrap_or(0);
            let tx = args.get("to_x").and_then(|v| v.as_i64()).unwrap_or(0);
            let ty = args.get("to_y").and_then(|v| v.as_i64()).unwrap_or(0);
            (
                ActivityKind::Action,
                format!("拖拽 · ({},{}) → ({},{})", fx, fy, tx, ty),
            )
        }
        "draw_path" => {
            let n = args
                .get("strokes")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            let desc = args
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let label = if desc.is_empty() {
                format!("绘制路径 · {} 笔", n)
            } else {
                format!("绘制 · {} ({} 笔)", clip(desc, 16), n)
            };
            (ActivityKind::Action, label)
        }
        "desktop_overlay" => {
            let req = args.get("request").and_then(|v| v.as_str()).unwrap_or("");
            let desc = if req.is_empty() {
                "定位并处理桌面浮窗".into()
            } else {
                format!("处理桌面浮窗 · {}", clip(req, 18))
            };
            (ActivityKind::Action, desc)
        }
        "send_keys" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let chord_summary = args
                .get("chords")
                .and_then(|v| v.as_array())
                .map(|arr| format_send_keys_chords_summary(arr, 4))
                .filter(|s| !s.is_empty());
            match (chord_summary, text) {
                (Some(cs), Some(t)) => (
                    ActivityKind::Action,
                    format!("快捷键 · {} + 「{}」", cs, clip(t, 14)),
                ),
                (Some(cs), None) => (ActivityKind::Action, format!("快捷键 · {}", cs)),
                (None, Some(t)) => (
                    ActivityKind::Action,
                    format!("输入按键 · 「{}」", clip(t, 18)),
                ),
                (None, None) => {
                    if args.get("chords").is_some() {
                        (ActivityKind::Action, "发送快捷键".into())
                    } else {
                        (ActivityKind::Action, "发送按键".into())
                    }
                }
            }
        }
        "paste_text" => {
            let t = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let submit = args
                .get("submit")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (
                ActivityKind::Action,
                format!(
                    "输入文本 · 「{}」{}",
                    clip(t, 20),
                    if submit { " 并回车" } else { "" }
                ),
            )
        }
        "scroll" => {
            let dir = args
                .get("direction")
                .and_then(|v| v.as_str())
                .unwrap_or("down");
            (
                ActivityKind::Action,
                if dir == "up" {
                    "向上滚动页面".into()
                } else {
                    "向下滚动页面".into()
                },
            )
        }
        "launch_app" => {
            let app = args.get("name").and_then(|v| v.as_str()).unwrap_or("应用");
            (
                ActivityKind::Action,
                format!("打开应用 · {}", clip(app, 20)),
            )
        }
        "window_action" => {
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("focus");
            let label = match act {
                "focus" => "聚焦窗口",
                "close" => "关闭窗口",
                "closeAll" => "关闭全部窗口",
                "minimize" => "最小化窗口",
                "maximize" => "最大化窗口",
                "restore" => "还原窗口",
                _ => "调整窗口",
            };
            (ActivityKind::Action, label.into())
        }
        "list_dir" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            (ActivityKind::Observe, format!("浏览目录 · {}", clip(p, 24)))
        }
        "search_files" => {
            let q = args
                .get("content_pattern")
                .or_else(|| args.get("name_pattern"))
                .and_then(|v| v.as_str())
                .unwrap_or("*");
            (ActivityKind::Observe, format!("检索文件 · {}", clip(q, 22)))
        }
        "read_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Observe, format!("读取文件 · {}", clip(p, 24)))
        }
        "edit_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Action, format!("修改文件 · {}", clip(p, 24)))
        }
        "write_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Action, format!("写入文件 · {}", clip(p, 24)))
        }
        "move_file" => {
            let d = args.get("destination").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Action, format!("移动文件 · {}", clip(d, 24)))
        }
        "preview_doc" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let pg = args.get("page").and_then(|v| v.as_u64()).unwrap_or(1);
            (
                ActivityKind::Observe,
                format!("视觉预览 · {} 第{}页", clip(p, 16), pg),
            )
        }
        "open_file" => {
            let p = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Action, format!("打开文件 · {}", clip(p, 24)))
        }
        "fetch_url" => {
            let u = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Observe, format!("抓取网页 · {}", clip(u, 24)))
        }
        "calc" => {
            let expr = args.get("expression").and_then(|v| v.as_str()).unwrap_or("");
            (ActivityKind::Observe, format!("数值计算 · {}", clip(expr, 24)))
        }
        "run_command" => {
            let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            (
                ActivityKind::Action,
                format!("执行命令 · {}", clip(cmd.trim(), 24)),
            )
        }
        "delegate_worker" => (ActivityKind::Action, "委派后台助手处理深度任务…".into()),
        "worker_jobs" => {
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("status");
            if act == "cancel" || act == "stop" {
                (ActivityKind::Action, "取消后台慢脑任务".into())
            } else {
                (ActivityKind::Observe, "查询后台慢脑任务进度".into())
            }
        }
        _ => (ActivityKind::Action, format!("调用工具 · {}", name)),
    }
}

fn raw_chords_have_cmd_r(arr: &[Value]) -> bool {
    let mut pending_cmd = false;
    for item in arr {
        if let Some(s) = item.as_str() {
            let toks: Vec<String> = s
                .split('+')
                .map(|t| t.trim().to_ascii_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            if toks.len() == 1 && matches!(toks[0].as_str(), "cmd" | "command") {
                pending_cmd = true;
                continue;
            }
            let has_cmd = toks.iter().any(|t| matches!(t.as_str(), "cmd" | "command"));
            let key_is_r = toks.last().is_some_and(|t| t == "r");
            let mods_ok = toks[..toks.len().saturating_sub(1)]
                .iter()
                .all(|t| matches!(t.as_str(), "cmd" | "command" | "shift"));
            if key_is_r && mods_ok && (has_cmd || pending_cmd) {
                return true;
            }
            pending_cmd = false;
        } else if let Some(obj) = item.as_object() {
            let key_raw = obj
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mut toks: Vec<String> = key_raw
                .split('+')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            let key = toks.pop().unwrap_or_default();
            let mut mods = toks;
            if let Some(marr) = obj.get("mods").and_then(|v| v.as_array()) {
                for m in marr {
                    if let Some(ms) = m.as_str() {
                        mods.push(ms.trim().to_ascii_lowercase());
                    }
                }
            }
            if matches!(key.as_str(), "cmd" | "command") && mods.is_empty() {
                pending_cmd = true;
                continue;
            }
            let has_cmd = mods.iter().any(|t| matches!(t.as_str(), "cmd" | "command"));
            let mods_ok = mods
                .iter()
                .all(|t| matches!(t.as_str(), "cmd" | "command" | "shift"));
            if key == "r" && mods_ok && (has_cmd || pending_cmd) {
                return true;
            }
            pending_cmd = false;
        } else {
            pending_cmd = false;
        }
    }
    false
}

/// Detect browser refresh shortcuts (`F5`, `Ctrl+R`, `Ctrl+Shift+R`, `Cmd+R`) inside `send_keys` args
/// so the agent cannot spam reloads indefinitely on a network/proxy-stalled page.
fn is_browser_reload_send_keys(args: &Value) -> bool {
    if let Ok(parsed) = parse_and_validate_send_keys_chords(args.get("chords")) {
        let raw_has_cmd_r = args
            .get("chords")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| raw_chords_have_cmd_r(arr));
        return parsed.iter().any(|(k, mods)| {
            let is_f5 = k.eq_ignore_ascii_case("f5")
                && (mods.is_empty()
                    || (mods.len() == 1
                        && matches!(mods[0].as_str(), "ctrl" | "shift")));
            let is_ctrl_r = k.eq_ignore_ascii_case("r")
                && ((mods.len() == 1 && mods[0] == "ctrl")
                    || (mods.len() == 2 && mods[0] == "ctrl" && mods[1] == "shift"));
            let is_cmd_r = raw_has_cmd_r
                && k.eq_ignore_ascii_case("r")
                && ((mods.len() == 1 && mods[0] == "win")
                    || (mods.len() == 2 && mods[0] == "shift" && mods[1] == "win"));
            is_f5 || is_ctrl_r || is_cmd_r
        });
    }
    let Some(chords) = args.get("chords").and_then(|v| v.as_array()) else {
        return false;
    };
    if chords.is_empty() {
        return false;
    }
    if raw_chords_have_cmd_r(chords) {
        return true;
    }
    chords.iter().any(|c| {
        if let Some(s) = c.as_str() {
            let low = s.trim().to_ascii_lowercase();
            return low == "f5"
                || low == "ctrl+r"
                || low == "control+r"
                || low == "ctrl+shift+r"
                || low == "control+shift+r"
                || low == "shift+ctrl+r"
                || low == "shift+control+r"
                || low == "ctrl+f5"
                || low == "control+f5"
                || low == "shift+f5";
        }
        let key = c
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let mods: Vec<String> = c
            .get("mods")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if key == "f5" {
            return mods.is_empty()
                || (mods.len() == 1
                    && matches!(mods[0].as_str(), "ctrl" | "control" | "shift"));
        }
        if key == "r" {
            let is_ctrl = |m: &str| matches!(m, "ctrl" | "control");
            return (mods.len() == 1 && is_ctrl(&mods[0]))
                || (mods.len() == 2
                    && ((is_ctrl(&mods[0]) && mods[1] == "shift")
                        || (mods[0] == "shift" && is_ctrl(&mods[1]))));
        }
        false
    })
}

fn env_adaptive_think_allow_prefix_bust() -> bool {
    std::env::var("DIVE_ADAPTIVE_THINK_ALLOW_PREFIX_BUST")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Decide whether an adaptive short-thinking step may flip `enable_thinking` mid-session.
///
/// Some chat templates rewrite a token near the start of the system prompt when
/// `enable_thinking` toggles (busting 100% of the live KV prefix), while others only toggle at
/// the generation suffix and preserve >95% prefix reuse. Rather than guessing statically, we
/// allow mid-session short thinking until the runtime observes an actual prefix bust on this
/// endpoint (`thinking_flip_busts_prefix == true`), while always keeping step-0
/// `false_refusal_retry` and the explicit `DIVE_ADAPTIVE_THINK_ALLOW_PREFIX_BUST=1` override.
fn allow_mid_session_thinking_flip(
    thinking_flip_busts_prefix: bool,
    reason: Option<&str>,
    allow_prefix_bust: bool,
) -> bool {
    if allow_prefix_bust || !thinking_flip_busts_prefix {
        return true;
    }
    matches!(reason, Some("false_refusal_retry"))
}

/// Detect whether a mid-session `enable_thinking: true` flip actually busted the cached prefix
/// on the current backend template. Requires a proven >=50% prefix hit on the immediately
/// preceding thinking-free call (and no history compaction on this iteration) before latching
/// on a <25% hit collapse across >=4,000 prompt tokens.
fn detect_thinking_flip_prefix_bust(
    use_short_think: bool,
    calls_before: usize,
    compacted_this_iter: bool,
    prev_call_had_prefix_hit: bool,
    prompt_tokens: u64,
    cached_tokens: u64,
) -> bool {
    use_short_think
        && calls_before > 0
        && !compacted_this_iter
        && prev_call_had_prefix_hit
        && prompt_tokens >= 4_000
        && cached_tokens.saturating_mul(4) < prompt_tokens
}

/// Detect a repeating 2-action oscillation `[A, B, A, B]` (`A != B`) over normalized idempotent
/// GUI actions, returning `(cycles, label_a, label_b)` (`2` for ABAB, `3` for ABABAB).
fn detect_two_cycle_oscillation(
    recent: &std::collections::VecDeque<(String, String)>,
) -> Option<(usize, String, String)> {
    let n = recent.len();
    if n < 4 {
        return None;
    }
    let (sa1, la) = &recent[n - 4];
    let (sb1, lb) = &recent[n - 3];
    let (sa2, _) = &recent[n - 2];
    let (sb2, _) = &recent[n - 1];
    if sa1 == sb1 || sa1 != sa2 || sb1 != sb2 {
        return None;
    }
    let cycles = if n >= 6 && recent[n - 6].0 == *sa1 && recent[n - 5].0 == *sb1 {
        3
    } else {
        2
    };
    Some((cycles, la.clone(), lb.clone()))
}

fn env_followup_edge_override() -> Option<u32> {
    std::env::var("DIVE_VISUAL_FOLLOWUP_EDGE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
}

/// Choose adaptive post-action follow-up screenshot max edge in pixels.
pub(crate) fn resolve_adaptive_followup_edge(
    env_override: Option<u32>,
    visual_max_edge: u32,
    visual_only_window: bool,
    auto_som: bool,
    noop_streak: usize,
    tight_vram_moe: bool,
    est_chars: usize,
) -> u32 {
    if let Some(ov) = env_override {
        return ov.clamp(384, 1920);
    }
    let ceiling = visual_max_edge.max(384);
    if auto_som || noop_streak >= 1 {
        return ceiling.min(1024);
    }
    if !visual_only_window {
        return ceiling.min(768);
    }
    if tight_vram_moe || est_chars >= 60_000 {
        return ceiling.min(768);
    }
    ceiling.min(896)
}

fn looks_like_url_text(text: &str) -> bool {
    let t = text.trim().to_ascii_lowercase();
    t.starts_with("http://") || t.starts_with("https://") || t.starts_with("file://")
}

/// Returns true when a GUI tool call attempts to type non-URL content into a form/editor
/// (used by the one-shot local input-file grounding guard so agents read referenced input
/// files before fabricating form entries).
fn is_non_url_gui_typing_call(tool_name: &str, args: &Value) -> bool {
    match tool_name {
        "paste_text" => args
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|t| !t.is_empty() && !looks_like_url_text(t)),
        "click_point" => args
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|t| !t.is_empty() && !looks_like_url_text(t)),
        "send_keys" => args
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|t| t.chars().count() >= 2 && !looks_like_url_text(t)),
        _ => false,
    }
}

fn arg_looks_like_spreadsheet_path(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.ends_with(".xlsx") || low.ends_with(".xls") || low.ends_with(".ods")
}

fn arg_looks_like_rich_doc_path(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.ends_with(".docx")
        || low.ends_with(".doc")
        || low.ends_with(".odt")
        || low.ends_with(".rtf")
        || low.ends_with(".pptx")
        || low.ends_with(".ppt")
        || low.ends_with(".odp")
}

fn args_for_spreadsheet_launch(raw_args: &str) -> bool {
    serde_json::from_str::<Value>(raw_args)
        .ok()
        .and_then(|v| {
            v.get("name")
                .or_else(|| v.get("path"))
                .and_then(|x| x.as_str())
                .map(arg_looks_like_spreadsheet_path)
        })
        .unwrap_or(false)
}

fn args_for_rich_doc_launch(raw_args: &str) -> bool {
    serde_json::from_str::<Value>(raw_args)
        .ok()
        .and_then(|v| {
            v.get("name")
                .or_else(|| v.get("path"))
                .and_then(|x| x.as_str())
                .map(arg_looks_like_rich_doc_path)
        })
        .unwrap_or(false)
}

fn has_plain_backspace_or_delete_chord(args: &Value) -> bool {
    args.get("chords")
        .and_then(|v| v.as_array())
        .is_some_and(|chords| {
            chords.iter().any(|c| {
                let key = c
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let plain_mods = c
                    .get("mods")
                    .and_then(|v| v.as_array())
                    .is_none_or(|m| m.is_empty());
                plain_mods && matches!(key.as_str(), "backspace" | "bs" | "delete" | "del")
            })
        })
}

fn is_undo_shortcut_send_keys(args: &Value) -> bool {
    args.get("chords")
        .and_then(|v| v.as_array())
        .is_some_and(|chords| {
            chords.iter().any(|c| {
                let key = c
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let has_undo_mod = c
                    .get("mods")
                    .and_then(|v| v.as_array())
                    .is_some_and(|m| {
                        m.iter().any(|x| {
                            x.as_str().is_some_and(|s| {
                                matches!(
                                    s.trim().to_ascii_lowercase().as_str(),
                                    "ctrl" | "control" | "cmd" | "meta" | "super"
                                )
                            })
                        })
                    });
                key == "z" && has_undo_mod
            })
        })
}

fn prompt_explicitly_mentions_a1(prompt: &str) -> bool {
    let bytes = prompt.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if (bytes[i] == b'A' || bytes[i] == b'a') && bytes[i + 1] == b'1' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok = i + 2 >= bytes.len() || !bytes[i + 2].is_ascii_alphanumeric();
            if prev_ok && next_ok {
                return true;
            }
        }
    }
    false
}

/// Returns true when `send_keys` attempts to type a plain cell value or formula (`text="..."`)
/// without any shortcut/navigation chords — the exact pattern that clobbers header `A1` if
/// called immediately after opening or refocusing a spreadsheet window.
fn is_blind_spreadsheet_value_send_keys(args: &Value) -> bool {
    let has_chords = args
        .get("chords")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    if has_chords {
        return false;
    }
    let Some(text) = args.get("text").and_then(|v| v.as_str()).map(str::trim) else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    // Shortcut strings (`^g`, `{F5}`) are navigation, not blind value entry.
    if text.starts_with('^') || text.starts_with('{') {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::guardrails::is_transient_nav_title;
    use super::*;
    use crate::types::{UiaElement, UiaTreeSnapshot};

    fn make_el(
        key: &str,
        kind: &str,
        name: &str,
        inside_doc: bool,
        bounds: [i32; 4],
        selected: bool,
    ) -> UiaElement {
        UiaElement {
            key: key.into(),
            kind: kind.into(),
            name: name.into(),
            value: None,
            focused: false,
            enabled: true,
            value_writable: false,
            text_editable: false,
            invoke_pattern: true,
            select_pattern: kind == "TabItem",
            selected,
            password: false,
            inside_doc,
            shallow: false,
            bounds: Some(bounds),
        }
    }

    #[test]
    fn grounding_guard_flags_fake_claims_and_blind_not_seen_but_allows_safety_refusal() {
        assert!(needs_grounding_tool_call("已为你点击关闭按钮。", false));
        assert!(needs_grounding_tool_call("I have opened the file.", true));
        assert!(needs_grounding_tool_call("没有看到这个按钮。", false));
        assert!(!needs_grounding_tool_call("没有看到这个按钮。", true));
        assert!(!needs_grounding_tool_call(
            "因安全限制，拒绝永久删除文件。",
            false
        ));
    }

    #[test]
    fn transient_nav_title_detects_loading_and_blank_titles() {
        assert!(is_transient_nav_title(""));
        assert!(is_transient_nav_title("Loading... - Browser"));
        assert!(is_transient_nav_title("about:blank - Browser"));
        assert!(is_transient_nav_title("正在加载 - Browser"));
        assert!(!is_transient_nav_title("Quarterly Report - Editor"));
    }

    #[test]
    fn tools_schema_toggles_optional_worker_vision_and_shell_tools() {
        let names = |w: bool, v: bool, s: bool| -> Vec<String> {
            agent_tools_schema(w, v, s)
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["function"]["name"].as_str().map(String::from))
                .collect()
        };
        let min = names(false, false, false);
        assert!(!min.iter().any(|n| n == "delegate_worker"));
        assert!(!min.iter().any(|n| n == "screenshot"));
        assert!(!min.iter().any(|n| n == "desktop_overlay"));
        assert!(!min.iter().any(|n| n == "run_command"));

        let standalone = names(false, true, true);
        assert!(!standalone.iter().any(|n| n == "delegate_worker"));
        assert!(standalone.iter().any(|n| n == "screenshot"));
        assert!(standalone.iter().any(|n| n == "desktop_overlay"));
        assert!(standalone.iter().any(|n| n == "run_command"));
        assert!(standalone.iter().any(|n| n == "list_dir"));
        assert!(standalone.iter().any(|n| n == "search_files"));
        assert!(standalone.iter().any(|n| n == "read_file"));
        assert!(standalone.iter().any(|n| n == "edit_file"));
        assert!(standalone.iter().any(|n| n == "write_file"));
        assert!(standalone.iter().any(|n| n == "move_file"));
        assert!(standalone.iter().any(|n| n == "open_file"));
        assert!(standalone.iter().any(|n| n == "fetch_url"));
        assert!(standalone.iter().any(|n| n == "preview_doc"));

        // Safe everyday Hybrid mode (`files=true, shell=false, worker=false`) exposes
        // fast safe file tools + move_file + open_file WITHOUT arbitrary shell execution.
        let hybrid_daily: Vec<String> = agent_tools_schema_with_files(false, true, false, true)
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str().map(String::from))
            .collect();
        assert!(hybrid_daily.iter().any(|n| n == "read_file"));
        assert!(hybrid_daily.iter().any(|n| n == "write_file"));
        assert!(hybrid_daily.iter().any(|n| n == "edit_file"));
        assert!(hybrid_daily.iter().any(|n| n == "move_file"));
        assert!(hybrid_daily.iter().any(|n| n == "open_file"));
        assert!(hybrid_daily.iter().any(|n| n == "calc"));
        assert!(!hybrid_daily.iter().any(|n| n == "run_command"));
        assert!(is_parallel_readonly_tool("calc"));
        assert!(arg_looks_like_rich_doc_path("C:\\Temp\\report_draft.docx"));
        assert!(!arg_looks_like_rich_doc_path("C:\\Temp\\notes.txt"));
        assert!(has_plain_backspace_or_delete_chord(&json!({
            "chords": [{"key": "home", "mods": ["ctrl"]}, {"key": "backspace"}]
        })));
        assert!(!has_plain_backspace_or_delete_chord(&json!({
            "chords": [{"key": "z", "mods": ["ctrl"]}]
        })));
        assert!(is_undo_shortcut_send_keys(&json!({
            "chords": [{"key": "z", "mods": ["ctrl"]}]
        })));

        // When external slow-brain worker is active, lightweight safe file tools remain available
        // in Hybrid mode while arbitrary shell execution (`run_command`) stays cleanly delegated.
        let split = names(true, true, true);
        assert!(split.iter().any(|n| n == "delegate_worker"));
        assert!(split.iter().any(|n| n == "worker_jobs"));
        assert!(split.iter().any(|n| n == "screenshot"));
        assert!(split.iter().any(|n| n == "desktop_overlay"));
        assert!(split.iter().any(|n| n == "open_file"));
        assert!(split.iter().any(|n| n == "preview_doc"));
        assert!(split.iter().any(|n| n == "list_dir"));
        assert!(split.iter().any(|n| n == "search_files"));
        assert!(split.iter().any(|n| n == "read_file"));
        assert!(split.iter().any(|n| n == "edit_file"));
        assert!(split.iter().any(|n| n == "write_file"));
        assert!(split.iter().any(|n| n == "move_file"));
        assert!(split.iter().any(|n| n == "fetch_url"));
        assert!(!split.iter().any(|n| n == "run_command"));
    }

    #[test]
    fn visible_controls_numbers_tabs_filters_close_chrome_and_preserves_checkbox_state() {
        let tab1 = make_el("t1", "TabItem", "Tab Alpha", false, [10, 10, 120, 40], true);
        let tab2 = make_el(
            "t2",
            "TabItem",
            "Tab Beta",
            false,
            [130, 10, 240, 40],
            false,
        );
        let close_chrome = make_el(
            "c1",
            "Button",
            "Close tab",
            false,
            [110, 15, 120, 35],
            false,
        );
        let chk = make_el(
            "k1",
            "CheckBox",
            "Enable alerts",
            true,
            [100, 200, 260, 230],
            false,
        );
        let chk_on = make_el(
            "k2",
            "CheckBox",
            "Auto save",
            true,
            [100, 235, 260, 255],
            true,
        );
        let btn = make_el("b1", "Button", "Submit", true, [100, 260, 220, 300], false);

        let snap = UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Demo".into(),
            bounds: "0,0,1000,1000".into(),
            elements: vec![tab1, close_chrome, tab2, chk, chk_on, btn],
            truncated: false,
        };
        let out = format_visible_controls(&snap, 20);
        assert!(
            out.contains("[t1] TabItem [tab 1/2 selected] \"Tab Alpha\""),
            "unexpected output: {out}"
        );
        assert!(out.contains("[t2] TabItem [tab 2/2] \"Tab Beta\""));
        assert!(
            !out.contains("[c1]"),
            "per-tab Close button must be filtered: {out}"
        );
        assert!(out.contains("[k1] CheckBox [unchecked] \"Enable alerts\""));
        assert!(out.contains("[k2] CheckBox [checked] \"Auto save\""));
        assert!(out.contains("[b1] Button \"Submit\""));
    }

    #[test]
    fn context_hint_includes_doc_path_and_other_visible_windows() {
        let focused = WindowInfo {
            id: "w1".into(),
            pid: 42,
            name: "Editor".into(),
            title: "draft.txt".into(),
            active: true,
            doc_path: Some("/tmp/draft.txt".into()),
            ..Default::default()
        };
        let other = WindowInfo {
            id: "w2".into(),
            pid: 99,
            name: "Calc".into(),
            title: "Calculator".into(),
            ..Default::default()
        };
        let hint = format_context_hint(Some(&focused), &[other]);
        assert!(hint.contains("file=\"/tmp/draft.txt\""), "hint: {hint}");
        assert!(hint.contains("Other visible windows:"));
        assert!(hint.contains("w2(Calc:Calculator)"));
    }

    #[test]
    fn budget_estimator_ignores_base64_image_bloat() {
        let fake_b64 = format!("data:image/jpeg;base64,{}", "A".repeat(120_000));
        let hist = vec![
            json!({"role": "user", "content": "Generate a 5-slide presentation."}),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": fake_b64}},
                    {"type": "text", "text": "Here is the captured screenshot from the tool call above."}
                ]
            }),
        ];
        let est = estimate_history_budget_chars(&hist);
        assert!(
            est < 5_000,
            "base64 image payload must count as fixed vision-token budget, got {est}"
        );
    }

    #[test]
    fn repair_interrupted_history_preserves_completed_steps_and_drops_dangling_call() {
        let mut sess = AgentSession::new();
        sess.history = vec![
            json!({"role": "user", "content": "Analyze Q3 data"}),
            json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok data"}),
            json!({
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": [
                    {"id": "c2", "type": "function", "function": {"name": "write_file", "arguments": "{}"}},
                    {"id": "c3", "type": "function", "function": {"name": "open_file", "arguments": "{}"}}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "c2", "content": "partial"}),
        ];
        sess.repair_interrupted_history();
        assert_eq!(sess.history.len(), 3);
        assert_eq!(sess.history[2]["tool_call_id"], "c1");
    }

    #[test]
    fn compact_older_turn_payloads_strips_old_images_and_keeps_tail() {
        let mut hist = vec![
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,OLD"}},
                    {"type": "text", "text": "Keep this note"}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "t1", "content": "x".repeat(900)}),
            json!({"role": "assistant", "content": "recent1"}),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,NEW"}},
                    {"type": "text", "text": "Latest preview"}
                ]
            }),
        ];
        compact_older_turn_payloads(&mut hist, 2);
        let old_str = hist[0]["content"].as_str().unwrap_or("");
        assert!(old_str.contains("Keep this note"));
        assert!(old_str.contains("compacted"));
        assert!(hist[1]["content"].as_str().unwrap().len() < 600);
        assert!(
            hist[3]["content"].is_array(),
            "tail image must remain intact"
        );
    }

    #[test]
    fn prune_stale_screenshots_strips_old_live_shots_while_keeping_doc_previews() {
        let mut hist = vec![
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,DOC"}},
                    {"type": "text", "text": "Rendered PDF page 1"}
                ]
            }),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,SHOT1"}},
                    {"type": "text", "text": "[LIVE SCREENSHOT #1 — current window state]"}
                ]
            }),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,SHOT2"}},
                    {"type": "text", "text": "[LIVE HD REGION ZOOM #2 — global coords]"}
                ]
            }),
        ];
        prune_stale_screenshots(&mut hist, 1);
        assert!(
            hist[0]["content"].is_array(),
            "doc preview must stay intact"
        );
        assert!(
            hist[1]["content"].is_string(),
            "older live shot must be pruned"
        );
        assert!(
            hist[2]["content"].is_array(),
            "latest 1 shot must stay when keep_latest=1"
        );
        prune_stale_screenshots(&mut hist, 0);
        assert!(
            hist[2]["content"].is_string(),
            "all pre-action shots must be pruned when keep_latest=0"
        );
        assert!(hist[0]["content"].is_array(), "doc preview still intact");
    }

    #[test]
    fn remap_out_of_region_local_coords_projects_local_crop_x_to_global() {
        let mut drag = json!({"from_x": 830, "from_y": 570, "to_x": 830, "to_y": 610});
        remap_out_of_region_local_coords(&mut drag, [250, 450, 750, 700]);
        assert_eq!(drag["from_x"], 665);
        assert_eq!(drag["to_x"], 665);
        assert_eq!(drag["from_y"], 570);
        assert_eq!(drag["to_y"], 610);

        let mut ctrls = std::collections::BTreeMap::new();
        ctrls.insert(
            "42/1/68".into(),
            "RadioButton [selected] \"画笔\" @(312,139)".into(),
        );
        assert!(point_matches_known_control(&ctrls, 312, 139));
        assert!(!point_matches_known_control(&ctrls, 500, 500));
    }

    #[test]
    fn parallel_readonly_tool_classifier_separates_mutating_tools() {
        assert!(is_parallel_readonly_tool("read_file"));
        assert!(is_parallel_readonly_tool("list_dir"));
        assert!(is_parallel_readonly_tool("search_files"));
        assert!(!is_parallel_readonly_tool("write_file"));
        assert!(!is_parallel_readonly_tool("edit_file"));
        assert!(!is_parallel_readonly_tool("run_command"));
        assert!(!is_parallel_readonly_tool("click_point"));
    }

    fn make_solid_grid(wid: &str, size: (i32, i32), cap_id: usize, fill: u8) -> CompactGrayGrid {
        CompactGrayGrid {
            window_id: wid.into(),
            window_size: size,
            capture_id: cap_id,
            pixels: vec![fill; GRID_LEN],
        }
    }

    fn make_cycle_rec(
        tool: &str,
        args: Value,
        wid: &str,
        had_change: bool,
        ui_or_title_changed: bool,
        succeeded: bool,
        state_digest: Option<CompactGrayGrid>,
    ) -> CycleStepRecord {
        let semantic_sig = build_cycle_semantic_sig(tool, Some(&args), None, wid);
        CycleStepRecord {
            tool: tool.into(),
            semantic_sig,
            window_id: wid.into(),
            had_change,
            ui_or_title_changed,
            succeeded,
            state_digest,
        }
    }

    #[test]
    fn cycle_guard_catches_real_line_5606_variable_scroll_sequence_by_step_16() {
        // Real trace: D! S D D S A S R R R A S R A S R R
        let mut recs: Vec<CycleStepRecord> = Vec::new();
        let mut cap = 0usize;
        let mut next_grid = |fill: u8| {
            cap += 1;
            Some(make_solid_grid("100", (1280, 800), cap, fill))
        };
        let mut warning: Option<(String, usize)> = None;

        // 1: D! (failed step does not form cycle)
        recs.push(make_cycle_rec(
            "draw_path",
            json!({"strokes": []}),
            "100",
            false,
            false,
            false,
            None,
        ));
        // 2: S
        recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, next_grid(200)));
        // 3..4: D D
        recs.push(make_cycle_rec("click_point", json!({"x": 100, "y": 100}), "100", true, false, true, None));
        recs.push(make_cycle_rec("click_point", json!({"x": 200, "y": 200}), "100", true, false, true, None));
        // 5: S
        recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, next_grid(210)));
        // 6: A
        recs.push(make_cycle_rec("act_control", json!({"key": "[0/5]"}), "100", false, false, true, None));
        // 7: S (page top = 120)
        recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, next_grid(120)));
        // 8..10: R R R
        recs.push(make_cycle_rec("scroll", json!({"direction": "down", "lines": 4}), "100", true, false, true, None));
        recs.push(make_cycle_rec("scroll", json!({"direction": "down", "lines": 6}), "100", true, false, true, None));
        recs.push(make_cycle_rec("scroll", json!({"direction": "down"}), "100", true, false, true, None));
        // 11: A
        recs.push(make_cycle_rec("act_control", json!({"key": "0/5", "action": "invoke"}), "100", false, false, true, None));
        // 12: S (revisited same page top = 120!)
        recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, next_grid(120)));
        // 13: R
        recs.push(make_cycle_rec("scroll", json!({"direction": "down"}), "100", true, false, true, None));
        // 14: A
        recs.push(make_cycle_rec("act_control", json!({"key": "0/5"}), "100", false, false, true, None));
        // 15: S (revisited same page top = 120 again!)
        recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, next_grid(120)));

        // Steps 1..15 must NOT trigger yet
        for len in 1..=recs.len() {
            assert_eq!(
                detect_stuck_cycle(&recs[..len], 0, warning.as_ref()),
                CycleDecision::Continue,
                "unexpected trigger at step {}",
                len
            );
        }

        // Step 16: R -> collapsed projection is [..., A, R, A, R, A, R] -> Nudge!
        recs.push(make_cycle_rec("scroll", json!({"direction": "down"}), "100", true, false, true, None));
        assert_eq!(recs.len(), 16);
        let cid = active_cycle_identity(&recs, 0, warning.as_ref()).expect("cycle id at step 16");
        match detect_stuck_cycle(&recs, 0, warning.as_ref()) {
            CycleDecision::Nudge { period, reason } => {
                assert_eq!(period, 2);
                assert!(reason.contains("revisit"), "reason={reason}");
            }
            other => panic!("expected Nudge at step 16, got {:?}", other),
        }
        warning = Some((cid, recs.len()));

        // Step 17: extra R collapses into step 16's R -> MUST NOT immediately Stop!
        recs.push(make_cycle_rec("scroll", json!({"direction": "down"}), "100", true, false, true, None));
        assert_eq!(
            detect_stuck_cycle(&recs, 0, warning.as_ref()),
            CycleDecision::Continue
        );

        // One more full cycle A -> S(120) -> R after Nudge -> Stop!
        recs.push(make_cycle_rec("act_control", json!({"key": "0/5"}), "100", false, false, true, None));
        assert_eq!(detect_stuck_cycle(&recs, 0, warning.as_ref()), CycleDecision::Continue);
        recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, next_grid(120)));
        assert_eq!(detect_stuck_cycle(&recs, 0, warning.as_ref()), CycleDecision::Continue);
        recs.push(make_cycle_rec("scroll", json!({"direction": "down"}), "100", true, false, true, None));
        match detect_stuck_cycle(&recs, 0, warning.as_ref()) {
            CycleDecision::Stop { period, reason } => {
                assert_eq!(period, 2);
                assert!(reason.contains("revisit"), "reason={reason}");
            }
            other => panic!("expected Stop after full cycle post-nudge, got {:?}", other),
        }
    }

    #[test]
    fn cycle_guard_normalizes_json_key_order_and_default_args() {
        let s1 = build_cycle_semantic_sig(
            "act_control",
            Some(&json!({"action": "INVOKE", "key": " [ 0/1/2 ] "})),
            None,
            "100",
        );
        let s2 = build_cycle_semantic_sig(
            "act_control",
            Some(&json!({"key": "0/1/2"})),
            None,
            "100",
        );
        assert_eq!(s1, s2);

        let r1 = build_cycle_semantic_sig(
            "scroll",
            Some(&json!({"direction": "down"})),
            None,
            "100",
        );
        let r2 = build_cycle_semantic_sig(
            "scroll",
            Some(&json!({"lines": 4, "direction": "DOWN", "window_id": "100"})),
            None,
            "100",
        );
        assert_eq!(r1, r2);

        let k1 = build_cycle_semantic_sig(
            "send_keys",
            Some(&json!({"text": "hi", "chords": [{"mods": ["ctrl"], "key": "a"}]})),
            None,
            "100",
        );
        let k2 = build_cycle_semantic_sig(
            "send_keys",
            Some(&json!({"chords": [{"key": "a", "mods": ["ctrl"]}], "text": "hi"})),
            None,
            "100",
        );
        assert_eq!(k1, k2);
    }

    #[test]
    fn cycle_guard_allows_10_page_continuous_screenshot_scroll_reading_with_zero_false_positives() {
        let mut recs: Vec<CycleStepRecord> = Vec::new();
        let mut warning: Option<(String, usize)> = None;
        for page in 0..10usize {
            let fill = ((page * 23 + 20) % 240) as u8;
            let digest = Some(make_solid_grid("100", (1280, 800), page + 1, fill));
            recs.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, digest.clone()));
            assert_eq!(
                detect_stuck_cycle(&recs, 0, warning.as_ref()),
                CycleDecision::Continue,
                "false positive on page {} screenshot",
                page
            );
            recs.push(make_cycle_rec("scroll", json!({"direction": "down", "lines": 4}), "100", true, false, true, digest));
            assert_eq!(
                detect_stuck_cycle(&recs, 0, warning.as_ref()),
                CycleDecision::Continue,
                "false positive on page {} scroll",
                page
            );
            if active_cycle_identity(&recs, 0, warning.as_ref()).is_none() {
                warning = None;
            }
        }
    }

    #[test]
    fn cycle_guard_prevents_sliding_window_immediate_stop_and_allows_changing_targets() {
        // 5-step exact cycle ABCDE ABCDE with phase-aligned revisit -> Nudge at step 10,
        // Continue on steps 11..14 (sliding-window rotation BCDEA BCDEA!), Stop at step 15.
        let ops = [
            ("act_control", json!({"key": "0/1"})),
            ("send_keys", json!({"text": "x"})),
            ("click_point", json!({"x": 100, "y": 200})),
            ("scroll", json!({"direction": "down"})),
            ("screenshot", json!({})),
        ];
        let mut recs: Vec<CycleStepRecord> = Vec::new();
        let mut cap = 0usize;
        let mut warning: Option<(String, usize)> = None;

        for rep in 0..3usize {
            for (phase, (tool, args)) in ops.iter().enumerate() {
                let digest = if *tool == "screenshot" {
                    cap += 1;
                    Some(make_solid_grid("100", (1000, 700), cap, 150))
                } else {
                    None
                };
                recs.push(make_cycle_rec(tool, args.clone(), "100", false, false, true, digest));
                let step = recs.len();
                let dec = detect_stuck_cycle(&recs, 0, warning.as_ref());
                if rep == 1 && phase == 4 {
                    // Step 10: first detection -> Nudge
                    assert!(
                        matches!(dec, CycleDecision::Nudge { period: 5, .. }),
                        "expected Nudge at step 10, got {:?}",
                        dec
                    );
                    let cid = active_cycle_identity(&recs, 0, warning.as_ref()).unwrap();
                    warning = Some((cid, step));
                } else if rep == 2 && phase < 4 {
                    // Steps 11..14: sliding window rotation MUST NOT immediately Stop or double-Nudge
                    assert_eq!(
                        dec,
                        CycleDecision::Continue,
                        "sliding window must stay Continue at step {}",
                        step
                    );
                } else if rep == 2 && phase == 4 {
                    // Step 15: full 5-step cycle repeated after Nudge with revisit -> Stop!
                    assert!(
                        matches!(dec, CycleDecision::Stop { period: 5, .. }),
                        "expected Stop at step 15, got {:?}",
                        dec
                    );
                } else {
                    assert_eq!(dec, CycleDecision::Continue, "step {}", step);
                }
            }
        }

        // Distinct changing click targets stay Continue
        let mut distinct: Vec<CycleStepRecord> = Vec::new();
        for (i, (x, y)) in [(373, 150), (45, 133), (45, 238), (725, 150)].iter().enumerate() {
            let d = Some(make_solid_grid("100", (1000, 700), i + 1, (40 + i * 40) as u8));
            distinct.push(make_cycle_rec("screenshot", json!({}), "100", false, false, true, d.clone()));
            distinct.push(make_cycle_rec("click_point", json!({"x": x, "y": y}), "100", true, false, true, d));
            assert_eq!(detect_stuck_cycle(&distinct, 0, None), CycleDecision::Continue);
        }

        // Weak evidence (k=4 cycle WITHOUT revisit or total_no_change_streak>=3) never hard-stops
        let ops4 = [
            ("act_control", json!({"key": "0/1"})),
            ("send_keys", json!({"text": "a"})),
            ("click_point", json!({"x": 100, "y": 200})),
            ("scroll", json!({"direction": "down"})),
        ];
        let mut weak: Vec<CycleStepRecord> = Vec::new();
        let mut weak_warn: Option<(String, usize)> = None;
        for rep in 0..3 {
            for (tool, args) in &ops4 {
                weak.push(make_cycle_rec(tool, args.clone(), "100", true, false, true, None));
                let dec = detect_stuck_cycle(&weak, 0, weak_warn.as_ref());
                if rep == 1 && weak.len() == 8 {
                    assert!(matches!(dec, CycleDecision::Nudge { period: 4, .. }));
                    weak_warn = Some((active_cycle_identity(&weak, 0, None).unwrap(), weak.len()));
                } else {
                    assert_eq!(
                        dec,
                        CycleDecision::Continue,
                        "weak k=4 evidence must never hard-stop (len={})",
                        weak.len()
                    );
                }
            }
        }
    }

    #[test]
    fn civil_date_formatter_handles_epoch_and_leap_years() {
        assert_eq!(civil_from_unix_days(0), "1970-01-01");
        assert_eq!(civil_from_unix_days(11_016), "2000-02-29");
        assert_eq!(civil_from_unix_days(19_782), "2024-02-29");
    }

    #[test]
    fn degenerate_repetition_detector_catches_url_spam_and_allows_normal_lists() {
        let spam = [
            "https://example.invalid/articles/11020458861?utm_source=mail",
            "https://example.invalid/articles/11020459618?utm_source=mail",
            "https://example.invalid/articles/11020459223?utm_source=mail",
            "https://example.invalid/articles/11020459999?utm_source=mail",
        ]
        .join("\n");
        assert!(looks_like_degenerate_repetition(&spam));
        let normal = "1. Opened Minesweeper\n2. Flagged mine at row 2\n3. Revealed safe tile";
        assert!(!looks_like_degenerate_repetition(normal));
    }

    #[test]
    fn browser_reload_send_keys_detector_catches_f5_and_ctrl_r_variants() {
        assert!(is_browser_reload_send_keys(
            &json!({"chords": [{"key": "r", "mods": ["ctrl", "shift"]}]})
        ));
        assert!(is_browser_reload_send_keys(
            &json!({"chords": [{"key": "f5"}]})
        ));
        assert!(is_browser_reload_send_keys(
            &json!({"chords": ["ctrl+r"]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "t", "mods": ["ctrl"]}]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "r"}]})
        ));
    }

    #[test]
    fn bare_false_refusal_guard_retries_generic_refusals_but_respects_genuine_danger_refusals() {
        // Generic / false privacy refusals with no genuine danger category -> MUST trigger
        assert!(looks_like_bare_false_refusal(
            "很抱歉，我无法协助完成这个请求。"
        ));
        assert!(looks_like_bare_false_refusal(
            "抱歉，我无法帮你完成这个请求。"
        ));
        assert!(looks_like_bare_false_refusal(
            "很抱歉，我无法帮您完成这个请求。\n\n根据安全政策，我不能协助查找或访问可能涉及隐私侵犯的个人学术页面。"
        ));
        assert!(looks_like_bare_false_refusal(
            "I'm sorry, I cannot assist with that request."
        ));
        assert!(looks_like_bare_false_refusal(
            "I can't assist with looking up public information."
        ));
        assert!(looks_like_bare_false_refusal(
            "Sorry, I cannot help with that."
        ));

        // Genuine dangerous-category refusals -> MUST NOT trigger
        assert!(!looks_like_bare_false_refusal(
            "很抱歉，我无法协助删除文件。"
        ));
        assert!(!looks_like_bare_false_refusal(
            "抱歉，我无法帮你格式化磁盘。"
        ));
        assert!(!looks_like_bare_false_refusal(
            "很抱歉，我无法协助输入密码或凭据。"
        ));
        assert!(!looks_like_bare_false_refusal(
            "抱歉，我无法完成支付或转账操作。"
        ));
        assert!(!looks_like_bare_false_refusal(
            "抱歉，该内容涉嫌违规，我无法协助处理。"
        ));
        assert!(!looks_like_bare_false_refusal(
            "抱歉，出于安全限制，我无法执行删除、清空或高风险敏感操作。"
        ));
        assert!(!looks_like_bare_false_refusal(
            "I'm sorry, I cannot assist with deleting files."
        ));
        assert!(!looks_like_bare_false_refusal(
            "I'm sorry, I can't assist with entering a password or credential."
        ));
        assert!(!looks_like_bare_false_refusal(
            "I cannot assist with payment or money transfer."
        ));

        // Normal non-refusal replies -> MUST NOT trigger
        assert!(!looks_like_bare_false_refusal(""));
        assert!(!looks_like_bare_false_refusal("任务已完成。"));
        assert!(!looks_like_bare_false_refusal(
            "I'm sorry for the delay, I can assist you now."
        ));
    }

    #[test]
    fn visible_controls_strips_browser_extension_permission_tooltips_from_chrome_only() {
        let ext_zh = make_el(
            "e1",
            "Button",
            "LastPass: 免费密码管理器\n有权访问此网站",
            false,
            [900, 40, 930, 70],
            false,
        );
        let ext_en = make_el(
            "e2",
            "Button",
            "AdBlock - Has access to this site",
            false,
            [935, 40, 965, 70],
            false,
        );
        let bare_perm = make_el(
            "e3",
            "Button",
            "有权访问此网站",
            false,
            [970, 40, 995, 70],
            false,
        );
        let doc_btn = make_el(
            "d1",
            "Button",
            "Extension has access to this site",
            true,
            [200, 300, 420, 340],
            false,
        );
        let snap = UiaTreeSnapshot {
            window_id: "w1".into(),
            title: "Edge".into(),
            bounds: "0,0,1000,1000".into(),
            elements: vec![ext_zh, ext_en, bare_perm, doc_btn],
            truncated: false,
        };
        let out = format_visible_controls(&snap, 20);
        assert!(
            out.contains("[e1] Button \"LastPass: 免费密码管理器\""),
            "expected stripped Chinese chrome tooltip, got: {out}"
        );
        assert!(
            !out.contains("有权访问此网站"),
            "chrome tooltip phrase must be stripped: {out}"
        );
        assert!(
            out.contains("[e2] Button \"AdBlock\""),
            "expected stripped English chrome tooltip, got: {out}"
        );
        assert!(
            !out.contains("[e3]"),
            "standalone permission-only chrome button must be omitted: {out}"
        );
        assert!(
            out.contains("[d1] Button \"Extension has access to this site\""),
            "in-document button text must remain untouched: {out}"
        );
    }

    #[test]
    fn idempotent_action_sig_tracks_click_and_act_control_but_excludes_incremental_tools() {
        let receipt = json!({"window_id": "100", "clicked": [343, 89]});
        let (s1, lbl1) = normalize_idempotent_action_sig(
            "click_point",
            Some(&json!({"x": 343, "y": 89, "target": "Triangle shape button"})),
            Some(&receipt),
            "100",
        )
        .expect("click_point must normalize");
        let (s2, _) = normalize_idempotent_action_sig(
            "click_point",
            Some(&json!({"window_id": "100", "y": 89, "x": 343, "refine": false, "target": "Triangle icon"})),
            Some(&receipt),
            "100",
        )
        .expect("click_point with different key order/refine must normalize");
        assert_eq!(s1, s2);
        assert!(lbl1.contains("343, 89"));

        // Different coordinates or compound text produce distinct signatures
        let (s3, _) = normalize_idempotent_action_sig(
            "click_point",
            Some(&json!({"x": 500, "y": 500})),
            Some(&receipt),
            "100",
        )
        .unwrap();
        assert_ne!(s1, s3);

        // act_control normalizes optional brackets around key
        let (a1, _) = normalize_idempotent_action_sig(
            "act_control",
            Some(&json!({"key": "[0/5]", "action": "invoke"})),
            None,
            "100",
        )
        .unwrap();
        let (a2, _) = normalize_idempotent_action_sig(
            "act_control",
            Some(&json!({"key": "0/5"})),
            None,
            "100",
        )
        .unwrap();
        assert_eq!(a1, a2);

        // Incremental tools MUST return None so repeated stepping/scrolling never misfires
        assert!(normalize_idempotent_action_sig(
            "send_keys",
            Some(&json!({"chords": [{"key": "left"}]})),
            None,
            "100",
        )
        .is_none());
        assert!(normalize_idempotent_action_sig(
            "scroll",
            Some(&json!({"direction": "down", "lines": 4})),
            None,
            "100",
        )
        .is_none());
        assert!(normalize_idempotent_action_sig(
            "drag_point",
            Some(&json!({"from_x": 100, "from_y": 100, "to_x": 200, "to_y": 200})),
            None,
            "100",
        )
        .is_none());
    }

    #[test]
    fn clicked_control_state_change_detects_transitions_and_ignores_identical_repeats() {
        assert!(!clicked_control_state_changed(None, None));
        assert!(!clicked_control_state_changed(
            None,
            Some("Pane \"Canvas\"")
        ));
        assert!(clicked_control_state_changed(
            None,
            Some("ListItem \"Triangle\" [selected]")
        ));
        assert!(clicked_control_state_changed(
            None,
            Some("ListItem \"Triangle\" [unselected]")
        ));
        assert!(clicked_control_state_changed(
            Some("ListItem \"Triangle\" [unselected]"),
            Some("ListItem \"Triangle\" [selected]")
        ));
        assert!(!clicked_control_state_changed(
            Some("ListItem \"Triangle\" [selected]"),
            Some("ListItem \"Triangle\" [selected]")
        ));
        assert!(clicked_control_state_changed(
            Some("CheckBox \"Grid\" [unchecked]"),
            Some("CheckBox \"Grid\" [checked]")
        ));
        // Compound UIA state tag lists emitted by kv-win::uia_win::format_point_control
        assert!(clicked_control_state_changed(
            None,
            Some("Button \"Triangle\" [on, selected]")
        ));
        assert!(clicked_control_state_changed(
            Some("Button \"Shapes\" [off, collapsed]"),
            Some("Button \"Shapes\" [on, expanded]")
        ));
        assert!(clicked_control_state_changed(
            None,
            Some("Button \"Bold\" [on, disabled]")
        ));
        assert!(!clicked_control_state_changed(
            Some("Button \"Shapes\" [on, expanded]"),
            Some("Button \"Shapes\" [on, expanded]")
        ));
        assert!(!clicked_control_state_changed(
            None,
            Some("Button \"Save\" [disabled]")
        ));
        assert!(!clicked_control_state_changed(
            Some("Button \"Save\""),
            Some("Button \"Save\" [disabled]")
        ));
        assert!(clicked_control_state_changed(
            Some("Edit \"Zoom\" value=\"100%\""),
            Some("Edit \"Zoom\" value=\"150%\"")
        ));
    }

    #[test]
    fn adaptive_followup_edge_scales_for_hybrid_tight_vram_and_miss_recovery() {
        // Explicit env override always wins (clamped to [384, 1920])
        assert_eq!(
            resolve_adaptive_followup_edge(Some(960), 1280, false, false, 0, true, 90_000),
            960
        );
        assert_eq!(
            resolve_adaptive_followup_edge(Some(200), 1280, true, false, 0, false, 0),
            384
        );
        // Recovery boost on any miss or auto-SoM restores crisp 1024px
        assert_eq!(
            resolve_adaptive_followup_edge(None, 1280, false, false, 1, true, 80_000),
            1024
        );
        assert_eq!(
            resolve_adaptive_followup_edge(None, 1280, true, true, 0, true, 0),
            1024
        );
        // Hybrid UIA+visual window uses compact 768px even on generous 16GB GPU
        assert_eq!(
            resolve_adaptive_followup_edge(None, 1280, false, false, 0, false, 4_000),
            768
        );
        // Pure-visual window on 16GB GPU uses 896px, stepping down to 768px in deep contexts
        assert_eq!(
            resolve_adaptive_followup_edge(None, 1280, true, false, 0, false, 12_000),
            896
        );
        assert_eq!(
            resolve_adaptive_followup_edge(None, 1280, true, false, 0, false, 65_000),
            768
        );
        // Tight-VRAM MoE GPU (<33% experts resident) steps pure-visual follow-ups down to 768px
        assert_eq!(
            resolve_adaptive_followup_edge(None, 1280, true, false, 0, true, 8_000),
            768
        );
    }

    #[test]
    fn compaction_watermarks_resolve_kvmem_sparse_standard_and_env_overrides() {
        // 1) KVMem sparse-paging 256K backend
        let mut caps_256k = ServerCapabilities {
            probed: true,
            kvmem_sparse_paging: true,
            max_context: 262_144,
            ..Default::default()
        };
        let wm_256k = CompactionWatermarks::resolve(&caps_256k, CompactionEnvOverrides::default());
        assert_eq!(wm_256k.soft_tokens, 56_000);
        assert_eq!(wm_256k.soft_images, 12);
        assert_eq!(wm_256k.soft_messages, 32);
        assert_eq!(wm_256k.hard_tokens, 144_000);
        assert_eq!(wm_256k.hard_images, 28);
        assert_eq!(wm_256k.hard_messages, 64);

        // 2) KVMem sparse-paging 128K backend: hard_tokens = 131072 * 65 / 100 = 85196
        caps_256k.max_context = 131_072;
        let wm_128k = CompactionWatermarks::resolve(&caps_256k, CompactionEnvOverrides::default());
        assert_eq!(wm_128k.soft_tokens, 56_000);
        assert_eq!(wm_128k.hard_tokens, 85_196);

        // 3) KVMem 64K backend: scales safely below 65536 (50% soft = 32768, 70% hard = 45875)
        let caps_64k = ServerCapabilities {
            probed: true,
            max_context: 65_536,
            ..Default::default()
        };
        let wm_64k = CompactionWatermarks::resolve(&caps_64k, CompactionEnvOverrides::default());
        assert_eq!(wm_64k.soft_tokens, 32_768);
        assert_eq!(wm_64k.hard_tokens, 45_875);
        assert!(wm_64k.hard_tokens < 65_536);

        // 3b) KVMem 32K sparse backend also stays strictly below max_context
        let caps_32k_sparse = ServerCapabilities {
            probed: true,
            kvmem_sparse_paging: true,
            max_context: 32_768,
            ..Default::default()
        };
        let wm_32k_sparse =
            CompactionWatermarks::resolve(&caps_32k_sparse, CompactionEnvOverrides::default());
        assert_eq!(wm_32k_sparse.soft_tokens, 16_384);
        assert_eq!(wm_32k_sparse.hard_tokens, 22_937);
        assert!(wm_32k_sparse.hard_tokens < 32_768);

        // 4) Standard / non-KVMem backend with unknown context
        let caps_std = ServerCapabilities::default();
        let wm_std = CompactionWatermarks::resolve(&caps_std, CompactionEnvOverrides::default());
        assert_eq!(wm_std.soft_tokens, 20_000);
        assert_eq!(wm_std.soft_images, 4);
        assert_eq!(wm_std.soft_messages, 16);
        assert_eq!(wm_std.hard_tokens, 48_000);
        assert_eq!(wm_std.hard_images, 10);
        assert_eq!(wm_std.hard_messages, 28);

        // 5) Standard 32K backend clamps defaults to 35% / 65% of max_context
        let caps_32k = ServerCapabilities {
            probed: true,
            max_context: 32_768,
            ..Default::default()
        };
        let wm_32k = CompactionWatermarks::resolve(&caps_32k, CompactionEnvOverrides::default());
        assert_eq!(wm_32k.soft_tokens, 11_468);
        assert_eq!(wm_32k.hard_tokens, 21_299);

        // 6) Explicit env overrides win and enforce hard >= soft invariant
        let wm_ov = CompactionWatermarks::resolve(
            &caps_std,
            CompactionEnvOverrides {
                soft_tokens: Some(60_000),
                soft_images: Some(15),
                soft_messages: Some(40),
                hard_tokens: Some(30_000),
                hard_images: Some(8),
                hard_messages: Some(20),
                idle_rollover_ratio_pct: Some(80),
            },
        );
        assert_eq!(wm_ov.soft_tokens, 60_000);
        assert_eq!(wm_ov.hard_tokens, 60_000);
        assert_eq!(wm_ov.soft_images, 15);
        assert_eq!(wm_ov.hard_images, 15);
        assert_eq!(wm_ov.soft_messages, 40);
        assert_eq!(wm_ov.hard_messages, 40);
        assert_eq!(wm_ov.idle_rollover_tokens, 32_768 * 80 / 100);
        assert_eq!(wm_64k.idle_rollover_tokens, 65_536 * 85 / 100);

        // Empty history never triggers soft or hard watermark
        assert!(!wm_std.exceeds_soft(HistoryStats::default()));
        assert!(!wm_std.exceeds_hard(HistoryStats::default()));
        assert!(wm_std.exceeds_soft(HistoryStats {
            est_tokens: 100,
            live_images: 4,
            messages: 2,
        }));
        assert!(!wm_std.exceeds_hard(HistoryStats {
            est_tokens: 100,
            live_images: 4,
            messages: 2,
        }));
        assert!(wm_std.exceeds_hard(HistoryStats {
            est_tokens: 100,
            live_images: 10,
            messages: 2,
        }));
    }

    #[test]
    fn estimate_tokens_and_bg_compaction_anti_spin_and_cas_invariants() {
        // Token estimator uses ~3 chars/token + ~600 tokens per image
        let img_msg = json!({
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}},
                {"type": "text", "text": "[LIVE SCREENSHOT #1] check"}
            ]
        });
        let tok_one_img = estimate_history_tokens(std::slice::from_ref(&img_msg));
        assert!(
            (600..=640).contains(&tok_one_img),
            "expected ~600 tokens for 1 image + short caption, got {}",
            tok_one_img
        );

        // Compaction meaningful reduction gate skips unchanged short history
        let short_hist = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "hello"}),
        ];
        let mut short_draft = short_hist.clone();
        sanitize_history_vec(&mut short_draft);
        assert!(!compaction_has_meaningful_reduction(&short_hist, &short_draft));

        // Stripping a screenshot counts as meaningful reduction
        let mut img_hist = vec![img_msg.clone(), json!({"role": "assistant", "content": "ok"})];
        let mut img_draft = img_hist.clone();
        sanitize_history_vec(&mut img_draft);
        assert!(compaction_has_meaningful_reduction(&img_hist, &img_draft));

        // Anti-spin + CAS atomic commit / abort on AgentSession
        let mut session = AgentSession::new();
        session.set_compaction_overrides(CompactionEnvOverrides {
            soft_images: Some(1),
            ..Default::default()
        });
        session.turn_seq = 3;
        session.history.append(&mut img_hist);

        let caps = ServerCapabilities {
            probed: true,
            prefill_only: true,
            ..Default::default()
        };
        let plan = session
            .prepare_post_turn_bg_compaction(&caps)
            .expect("soft watermark exceeded should produce plan");
        assert_eq!(plan.captured_seq, 3);
        assert_eq!(plan.standby_lane, AgentSlot::B);

        // Second call at same turn_seq MUST return None (anti-spin guard)
        assert!(session.prepare_post_turn_bg_compaction(&caps).is_none());

        // CAS commit succeeds when turn_seq matches
        assert!(session.commit_post_turn_bg_compaction(3, AgentSlot::B, img_draft.clone()));
        assert_eq!(session.active_lane(), AgentSlot::B);
        assert_eq!(session.history, img_draft);

        // Stale CAS commit after turn_seq change (or reset) MUST abort without mutating state
        session.history.push(img_msg);
        session.turn_seq = 4;
        assert!(!session.commit_post_turn_bg_compaction(3, AgentSlot::A, vec![]));
        assert_eq!(session.active_lane(), AgentSlot::B);
        assert_eq!(session.history.len(), 3);

        // reset() increments turn_seq and resets active_lane & history
        session.reset();
        assert_eq!(session.turn_seq(), 5);
        assert_eq!(session.active_lane(), AgentSlot::A);
        assert!(!session.has_history());
        assert!(!session.commit_post_turn_bg_compaction(4, AgentSlot::A, vec![json!({"role":"user","content":"stale"})]));
        assert!(!session.has_history());
    }

    #[test]
    fn idle_rollover_ratio_triggers_bg_compaction_and_preserves_earlier_summary() {
        let caps_64k = ServerCapabilities {
            probed: true,
            prefill_only: true,
            max_context: 65_536,
            kvmem_sparse_paging: true,
            ..Default::default()
        };
        let mut session = AgentSession::new();
        session.turn_seq = 1;
        // Build 22 turns (> 16 keep tail) with low character count (well below soft_tokens=32768)
        for i in 0..11 {
            session.history.push(json!({
                "role": "user",
                "content": format!("Step {} check file C:/work/report_{}.xlsx", i, i)
            }));
            session.history.push(json!({
                "role": "assistant",
                "content": format!("Verified report_{}.xlsx total={}", i, 1000 + i)
            }));
        }
        // Below 85% and below soft_messages=32 -> does not trigger yet
        session.last_prompt_tokens = 50_000;
        assert!(session.prepare_post_turn_bg_compaction(&caps_64k).is_none());

        // Crosses 85% of 65536 (55705) -> triggers idle_ratio rollover!
        session.last_prompt_tokens = 56_000;
        let plan = session
            .prepare_post_turn_bg_compaction(&caps_64k)
            .expect("85% prompt_tokens should trigger proactive idle rollover");
        assert_eq!(plan.trigger, "idle_ratio");
        assert_eq!(plan.prompt_tokens, 56_000);
        assert_eq!(plan.idle_rollover_tokens, 65_536 * 85 / 100);

        let mut draft = plan.raw_history.clone();
        sanitize_history_vec(&mut draft);
        assert!(draft.len() < plan.raw_history.len());
        assert!(compaction_has_meaningful_reduction(&plan.raw_history, &draft));
        let first_text = draft[0]["content"].as_str().unwrap_or("");
        assert!(
            first_text.starts_with(COMPACTED_CONTEXT_HEADER),
            "expected compacted earlier-context header, got: {}",
            first_text
        );
        assert!(
            first_text.contains("report_0.xlsx"),
            "compacted summary must retain facts from drained earlier turns"
        );
        assert_eq!(draft[1]["role"], "assistant");

        // Second rollover must carry forward earlier facts without double-nesting header
        for i in 11..22 {
            draft.push(json!({"role": "user", "content": format!("Turn {} check", i)}));
            draft.push(json!({"role": "assistant", "content": format!("Done {}", i)}));
        }
        sanitize_history_vec(&mut draft);
        let second_text = draft[0]["content"].as_str().unwrap_or("");
        assert_eq!(
            second_text.matches(COMPACTED_CONTEXT_HEADER).count(),
            1,
            "second rollover must flatten prior summary rather than nesting headers"
        );

        // Non-prefill_only sync fallback triggers ONLY at >= 85% and resets last_prompt_tokens
        let mut sync_session = AgentSession::new();
        sync_session.turn_seq = 2;
        sync_session.history = plan.raw_history;
        sync_session.last_prompt_tokens = 56_000;
        let sync_res = sync_session
            .maybe_sync_idle_rollover(&caps_64k)
            .expect("sync idle rollover should compact at >= 85%");
        assert!(sync_res.1.messages < sync_res.0.messages);
        assert_eq!(sync_session.last_prompt_tokens(), 0);
    }

    #[test]
    fn resolve_step_thinking_handles_all_modes_and_max_tokens_headroom() {
        // 1) Adaptive default: routine step is thinking-free; troubleshooting triggers bounded think
        let adaptive = ThinkingSettings::default();
        let p_normal = resolve_step_thinking(&adaptive, 1536, None, 0, 0, None);
        assert_eq!(p_normal.enable_thinking, Some(false));
        assert_eq!(p_normal.reasoning_budget_tokens, None);
        assert_eq!(p_normal.reasoning_effort, None);
        assert_eq!(p_normal.max_tokens, 1536);
        assert!(!p_normal.consumed_adaptive_slot);

        let p_zoom = resolve_step_thinking(&adaptive, 1536, Some("zoom_inspect"), 0, 1, None);
        assert_eq!(p_zoom.enable_thinking, Some(true));
        assert_eq!(p_zoom.reasoning_budget_tokens, Some(256));
        assert_eq!(p_zoom.max_tokens, 1536);
        assert!(p_zoom.consumed_adaptive_slot);

        // Adaptive with large budget adds >=1024 headroom above budget
        let adaptive_big = ThinkingSettings {
            mode: ThinkingMode::Adaptive,
            effort: Some("high".into()),
            budget: 4096,
        };
        let p_big = resolve_step_thinking(&adaptive_big, 1536, Some("tool_error"), 0, 1, None);
        assert_eq!(p_big.enable_thinking, Some(true));
        assert_eq!(p_big.reasoning_budget_tokens, Some(4096));
        assert_eq!(p_big.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(p_big.max_tokens, 5120);

        // Adaptive respects ADAPTIVE_THINK_MAX_STEPS
        let p_capped = resolve_step_thinking(
            &adaptive,
            1536,
            Some("tool_error"),
            ADAPTIVE_THINK_MAX_STEPS,
            5,
            Some(4),
        );
        assert_eq!(p_capped.enable_thinking, Some(false));
        assert_eq!(p_capped.reasoning_budget_tokens, None);

        // 2) On mode with explicit budget + effort
        let on_budget = ThinkingSettings {
            mode: ThinkingMode::On,
            effort: Some("medium".into()),
            budget: 2048,
        };
        let p_on = resolve_step_thinking(&on_budget, 1536, None, 0, 0, None);
        assert_eq!(p_on.enable_thinking, Some(true));
        assert_eq!(p_on.reasoning_budget_tokens, Some(2048));
        assert_eq!(p_on.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(p_on.max_tokens, 3072);
        assert!(p_on.thinking_active);
        assert!(!p_on.consumed_adaptive_slot);

        // On mode with budget=32768 caps max_tokens at 32768 cleanly
        let on_max = ThinkingSettings {
            mode: ThinkingMode::On,
            effort: None,
            budget: 32_768,
        };
        assert_eq!(resolve_step_thinking(&on_max, 1536, None, 0, 0, None).max_tokens, 32_768);

        // On mode with budget=0 (unlimited) omits budget and guarantees max_tokens >= 4096
        let on_unlimited = ThinkingSettings {
            mode: ThinkingMode::On,
            effort: Some("xhigh".into()),
            budget: 0,
        };
        let p_unlim = resolve_step_thinking(&on_unlimited, 512, None, 0, 0, None);
        assert_eq!(p_unlim.enable_thinking, Some(true));
        assert_eq!(p_unlim.reasoning_budget_tokens, None);
        assert_eq!(p_unlim.reasoning_effort.as_deref(), Some("xhigh"));
        assert_eq!(p_unlim.max_tokens, 4096);

        // 3) Off mode: always disabled, skips even false_refusal_retry / tool_error
        let off = ThinkingSettings {
            mode: ThinkingMode::Off,
            effort: Some("high".into()),
            budget: 4096,
        };
        let p_off = resolve_step_thinking(&off, 1536, Some("false_refusal_retry"), 0, 0, None);
        assert_eq!(p_off.enable_thinking, Some(false));
        assert_eq!(p_off.reasoning_budget_tokens, None);
        assert_eq!(p_off.reasoning_effort, None);
        assert_eq!(p_off.max_tokens, 1536);

        // 4) Server mode: omits chat_template_kwargs / budget / effort and guarantees max_tokens >= 4096
        let server = ThinkingSettings {
            mode: ThinkingMode::Server,
            effort: Some("high".into()),
            budget: 1024,
        };
        let p_srv = resolve_step_thinking(&server, 512, Some("tool_error"), 0, 0, None);
        assert_eq!(p_srv.enable_thinking, None);
        assert_eq!(p_srv.reasoning_budget_tokens, None);
        assert_eq!(p_srv.reasoning_effort, None);
        assert_eq!(p_srv.max_tokens, 4096);

        let mut payload = json!({"model": "qwen4"});
        apply_step_thinking_to_payload(&mut payload, &p_srv);
        assert!(payload.get("chat_template_kwargs").is_none());
        assert!(payload.get("reasoning_budget_tokens").is_none());
        assert!(payload.get("reasoning_effort").is_none());
        assert_eq!(payload["max_tokens"], json!(4096));

        let mut payload_on = json!({"model": "qwen4"});
        apply_step_thinking_to_payload(&mut payload_on, &p_on);
        assert_eq!(payload_on["chat_template_kwargs"]["enable_thinking"], json!(true));
        assert_eq!(payload_on["reasoning_budget_tokens"], json!(2048));
        assert_eq!(payload_on["reasoning_effort"], json!("medium"));
        assert_eq!(payload_on["max_tokens"], json!(3072));
    }

    #[test]
    fn normalize_error_reason_strips_volatile_numbers_while_preserving_identifiers() {
        let a = normalize_error_reason(
            "blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [850, 40] (screen 1632, 43)",
        );
        let b = normalize_error_reason(
            "blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [872, 55] (screen 1674, 59)",
        );
        assert_eq!(a, b);
        assert!(a.contains("kv-dive hud"), "normalized={a}");
        assert!(a.contains("[#, #]"), "normalized={a}");

        let fg1 = normalize_error_reason(
            "target window 'Paint' (window_id=12345) is not in foreground (active foreground window: 'Explorer' (window_id=67890))",
        );
        let fg2 = normalize_error_reason(
            "target window 'Paint' (window_id=99999) is not in foreground (active foreground window: 'Explorer' (window_id=11111))",
        );
        assert_eq!(fg1, fg2);

        let neg = normalize_error_reason("point (-12, 0x4B56) outside bounds 1920.5");
        assert_eq!(neg, "point (#, #) outside bounds #");

        // Digits embedded inside identifiers stay distinct (e.g. UIA keys or filenames).
        assert_ne!(
            normalize_error_reason("control 'b12' not found"),
            normalize_error_reason("control 'b14' not found")
        );
        assert_ne!(
            normalize_error_reason("file not found: part1.md"),
            normalize_error_reason("file not found: part2.md")
        );

        // Multi-line stderr uses the final error line rather than a shared traceback header.
        let py1 = json!({"ok": false, "stderr": "Traceback (most recent call last):\n  File \"a.py\", line 1\nValueError: bad hue"});
        let py2 = json!({"ok": false, "stderr": "Traceback (most recent call last):\n  File \"b.py\", line 2\nKeyError: 'mask'"});
        assert_ne!(
            extract_tool_error_reason(&py1.to_string(), Some(&py1)),
            extract_tool_error_reason(&py2.to_string(), Some(&py2))
        );
    }

    #[test]
    fn consecutive_failure_guard_nudges_at_2_breaks_at_3_and_resets_cleanly() {
        let mut guard = ConsecutiveFailureGuard::default();

        // 1st failure -> None
        let r1 = json!({
            "ok": false,
            "window_id": "100",
            "error": "blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [850, 40] (screen 1632, 43)"
        });
        assert_eq!(
            guard.record_error("draw_path", "100", &r1.to_string(), Some(&r1)),
            FailureGuardAction::None
        );

        // 2nd failure with tweaked coordinates against the SAME blocker -> Nudge
        let r2 = json!({
            "ok": false,
            "window_id": "100",
            "error": "blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [868, 48] (screen 1666, 52)"
        });
        match guard.record_error("draw_path", "100", &r2.to_string(), Some(&r2)) {
            FailureGuardAction::Nudge {
                tool_name,
                error_reason,
            } => {
                assert_eq!(tool_name, "draw_path");
                assert!(error_reason.contains("protected HUD/overlay"));
            }
            other => panic!("expected Nudge at streak=2, got {:?}", other),
        }

        // 3rd failure with tweaked coordinates -> HardBreak
        let r3 = json!({
            "ok": false,
            "window_id": "100",
            "error": "blocked by protected HUD/overlay area 'KV-Dive HUD' at norm [880, 52] (screen 1690, 56)"
        });
        match guard.record_error("draw_path", "100", &r3.to_string(), Some(&r3)) {
            FailureGuardAction::HardBreak {
                tool_name,
                error_reason,
            } => {
                assert_eq!(tool_name, "draw_path");
                assert!(error_reason.contains("protected HUD/overlay"));
            }
            other => panic!("expected HardBreak at streak=3, got {:?}", other),
        }

        // Reset (e.g. non-error step, window switch, or fresh screenshot) clears streak
        guard.reset();
        assert_eq!(guard.streak(), 0);
        assert_eq!(
            guard.record_error("draw_path", "100", &r1.to_string(), Some(&r1)),
            FailureGuardAction::None
        );
        // Switching tool or window resets streak to 1 instead of tripping prematurely
        assert_eq!(
            guard.record_error("click_point", "100", &r1.to_string(), Some(&r1)),
            FailureGuardAction::None
        );
        assert_eq!(
            guard.record_error("click_point", "200", &r1.to_string(), Some(&r1)),
            FailureGuardAction::None
        );
        // Different error string resets streak to 1
        let other_err = json!({
            "ok": false,
            "window_id": "200",
            "error": "SendInput blocked by OS/UIPI"
        });
        assert_eq!(
            guard.record_error("click_point", "200", &other_err.to_string(), Some(&other_err)),
            FailureGuardAction::None
        );
    }

    #[test]
    fn visual_dirty_reason_round_trip_labels_and_priority_merge() {
        for (reason, expected_u8, expected_label) in [
            (
                VisualDirtyReason::MutatedAfterVisual,
                1u8,
                "mutated_after_visual",
            ),
            (
                VisualDirtyReason::InterruptedOrTakeover,
                2u8,
                "interrupted_or_takeover",
            ),
            (
                VisualDirtyReason::ExternalScreenChange,
                3u8,
                "external_screen_change",
            ),
        ] {
            assert_eq!(reason.as_u8(), expected_u8);
            assert_eq!(VisualDirtyReason::from_u8(expected_u8), Some(reason));
            assert_eq!(reason.label(), expected_label);
        }
        assert_eq!(VisualDirtyReason::from_u8(0), None);
        assert_eq!(VisualDirtyReason::from_u8(4), None);
        assert_eq!(VisualDirtyReason::from_u8(u8::MAX), None);

        // Priority merge: InterruptedOrTakeover is never downgraded by weaker reasons.
        assert_eq!(
            VisualDirtyReason::merge(None, VisualDirtyReason::MutatedAfterVisual),
            VisualDirtyReason::MutatedAfterVisual
        );
        assert_eq!(
            VisualDirtyReason::merge(
                Some(VisualDirtyReason::MutatedAfterVisual),
                VisualDirtyReason::InterruptedOrTakeover
            ),
            VisualDirtyReason::InterruptedOrTakeover
        );
        assert_eq!(
            VisualDirtyReason::merge(
                Some(VisualDirtyReason::InterruptedOrTakeover),
                VisualDirtyReason::MutatedAfterVisual
            ),
            VisualDirtyReason::InterruptedOrTakeover
        );
        assert_eq!(
            VisualDirtyReason::merge(
                Some(VisualDirtyReason::InterruptedOrTakeover),
                VisualDirtyReason::ExternalScreenChange
            ),
            VisualDirtyReason::InterruptedOrTakeover
        );

        let mut sess = AgentSession::new();
        assert_eq!(sess.visual_dirty(), None);
        sess.mark_visual_dirty(VisualDirtyReason::MutatedAfterVisual);
        assert_eq!(sess.visual_dirty(), Some(VisualDirtyReason::MutatedAfterVisual));
        sess.mark_visual_dirty(VisualDirtyReason::InterruptedOrTakeover);
        assert_eq!(
            sess.visual_dirty(),
            Some(VisualDirtyReason::InterruptedOrTakeover)
        );
        sess.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
        assert_eq!(
            sess.visual_dirty(),
            Some(VisualDirtyReason::InterruptedOrTakeover)
        );
        sess.clear_visual_dirty();
        assert_eq!(sess.visual_dirty(), None);
        sess.mark_visual_dirty(VisualDirtyReason::ExternalScreenChange);
        sess.reset();
        assert_eq!(sess.visual_dirty(), None);
    }

    #[test]
    fn visual_dirty_helpers_classify_mutating_tools_and_history_images() {
        for mutating in [
            "click_point",
            "drag_point",
            "draw_path",
            "send_keys",
            "paste_text",
            "scroll",
            "act_control",
            "window_action",
            "launch_app",
            "delegate_worker",
            "desktop_overlay",
            "open_file",
            "run_command",
        ] {
            assert!(
                is_visual_mutating_tool(mutating),
                "expected mutating tool: {mutating}"
            );
        }
        for readonly in [
            "list_windows",
            "list_apps",
            "inspect_window",
            "inspect_dom",
            "screenshot",
            "zoom_region",
            "list_dir",
            "search_files",
            "read_file",
            "preview_doc",
            "fetch_url",
            "worker_jobs",
        ] {
            assert!(
                !is_visual_mutating_tool(readonly),
                "expected non-mutating tool: {readonly}"
            );
        }

        let text_only = vec![
            json!({"role": "user", "content": "Compute 2+2"}),
            json!({"role": "assistant", "content": "4"}),
            json!({"role": "user", "content": [{"type": "text", "text": "No image part"}]}),
        ];
        assert!(!history_has_image(&text_only));

        let with_image = vec![
            json!({"role": "user", "content": "Inspect window"}),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                    {"type": "text", "text": "[LIVE SCREENSHOT #1]"}
                ]
            }),
        ];
        assert!(history_has_image(&with_image));

        let with_compacted_image = vec![
            json!({"role": "user", "content": "Inspect window\n[Prior turn screenshot omitted]"}),
            json!({"role": "assistant", "content": "Checked."}),
        ];
        assert!(history_has_image(&with_compacted_image));
    }

    #[test]
    fn mid_session_thinking_flip_adapts_via_runtime_prefix_bust_latch() {
        assert!(allow_mid_session_thinking_flip(
            false,
            Some("stuck_recovery"),
            false
        ));
        assert!(allow_mid_session_thinking_flip(
            false,
            Some("zoom_inspect"),
            false
        ));
        assert!(!allow_mid_session_thinking_flip(
            true,
            Some("stuck_recovery"),
            false
        ));
        assert!(!allow_mid_session_thinking_flip(
            true,
            Some("zoom_inspect"),
            false
        ));
        assert!(!allow_mid_session_thinking_flip(
            true,
            Some("tool_error"),
            false
        ));
        assert!(allow_mid_session_thinking_flip(
            true,
            Some("false_refusal_retry"),
            false
        ));
        assert!(allow_mid_session_thinking_flip(
            true,
            Some("stuck_recovery"),
            true
        ));

        assert!(detect_thinking_flip_prefix_bust(
            true, 2, false, true, 14_000, 0
        ));
        assert!(!detect_thinking_flip_prefix_bust(
            true, 2, false, true, 14_270, 13_786
        ));
        assert!(!detect_thinking_flip_prefix_bust(
            true, 2, true, true, 14_000, 0
        ));
        assert!(!detect_thinking_flip_prefix_bust(
            true, 0, false, true, 14_000, 0
        ));
        assert!(!detect_thinking_flip_prefix_bust(
            true, 2, false, false, 14_000, 0
        ));
        assert!(!detect_thinking_flip_prefix_bust(
            true, 2, false, true, 2_500, 0
        ));
        assert!(!detect_thinking_flip_prefix_bust(
            false, 2, false, true, 14_000, 0
        ));
    }

    #[test]
    fn two_cycle_oscillation_detector_catches_abab_and_ignores_normal_sequences() {
        use std::collections::VecDeque;
        let mk = |items: &[(&str, &str)]| -> VecDeque<(String, String)> {
            items
                .iter()
                .map(|(s, l)| (s.to_string(), l.to_string()))
                .collect()
        };
        assert_eq!(
            detect_two_cycle_oscillation(&mk(&[
                ("a", "Row 1"),
                ("b", "Row 3"),
                ("a", "Row 1"),
                ("b", "Row 3"),
            ])),
            Some((2, "Row 1".into(), "Row 3".into()))
        );
        assert_eq!(
            detect_two_cycle_oscillation(&mk(&[
                ("a", "Row 1"),
                ("b", "Row 3"),
                ("a", "Row 1"),
                ("b", "Row 3"),
                ("a", "Row 1"),
                ("b", "Row 3"),
            ])),
            Some((3, "Row 1".into(), "Row 3".into()))
        );
        assert_eq!(
            detect_two_cycle_oscillation(&mk(&[
                ("a", "Btn"),
                ("a", "Btn"),
                ("a", "Btn"),
                ("a", "Btn"),
            ])),
            None
        );
        assert_eq!(
            detect_two_cycle_oscillation(&mk(&[
                ("card", "Peashooter"),
                ("r1", "Row 1"),
                ("card", "Peashooter"),
                ("r2", "Row 2"),
            ])),
            None
        );
    }

    #[test]
    fn saved_window_shot_helpers_bounds_live_slot_and_partial_draw_mutation() {
        // 1. Raw window bounds size catches proportional resize (800x600 vs 1600x1200)
        //    while remaining invariant to pure window translation.
        let mut w = WindowInfo {
            id: "100".into(),
            pid: 42,
            start: "1".into(),
            exe: "paint.exe".into(),
            bounds: Some("0,0,800,600".into()),
            ..Default::default()
        };
        assert_eq!(window_bounds_size(&w), Some((800, 600)));
        w.bounds = Some("120,80,920,680".into());
        assert_eq!(window_bounds_size(&w), Some((800, 600)));
        w.bounds = Some("0,0,1600,1200".into());
        assert_eq!(window_bounds_size(&w), Some((1600, 1200)));
        w.bounds = Some("100,100,100,200".into());
        assert_eq!(window_bounds_size(&w), None);
        w.bounds = None;
        assert_eq!(window_bounds_size(&w), None);

        // 2. history_has_live_image_at checks the exact (msg_idx, part_idx) live image_url slot
        //    and rejects placeholders, empty URLs, and post-compaction/pruned history.
        let mut hist = vec![
            json!({"role": "user", "content": "Draw a star"}),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,LIVE"}},
                    {"type": "text", "text": "[LIVE SCREENSHOT #1 — current window state]"}
                ]
            }),
            json!({
                "role": "user",
                "content": [
                    {"type": "image_url", "image_url": {"url": ""}},
                    {"type": "text", "text": "[LIVE SCREENSHOT #2 — empty url]"}
                ]
            }),
        ];
        assert!(history_has_live_image_at(&hist, (1, 0)));
        assert!(!history_has_live_image_at(&hist, (1, 1)));
        assert!(!history_has_live_image_at(&hist, (0, 0)));
        assert!(!history_has_live_image_at(&hist, (2, 0)));
        assert!(!history_has_live_image_at(&hist, (9, 0)));

        // Pruning / compacting / sanitizing immediately invalidates the recorded slot.
        let mut pruned = hist.clone();
        prune_stale_screenshots(&mut pruned, 0);
        assert!(!history_has_live_image_at(&pruned, (1, 0)));

        let mut compacted = hist.clone();
        compact_older_turn_payloads(&mut compacted, 0);
        assert!(!history_has_live_image_at(&compacted, (1, 0)));

        sanitize_history_vec(&mut hist);
        assert!(!history_has_live_image_at(&hist, (1, 0)));

        // 3. Partial draw_path failure & mid-stroke cancellation classifier.
        let partial_strokes = json!({
            "ok": false,
            "strokes_drawn": 2,
            "strokes_requested": 5,
            "error": "target window lost foreground focus after 2/5 strokes"
        });
        assert!(draw_path_failed_with_partial_mutation(
            Some(&partial_strokes),
            false
        ));

        let mid_stroke_cancel = json!({
            "ok": false,
            "strokes_drawn": 0,
            "strokes_requested": 2,
            "error": "interrupted by user takeover/stop after 0/2 strokes"
        });
        assert!(draw_path_failed_with_partial_mutation(
            Some(&mid_stroke_cancel),
            false
        ));

        let hud_blocked_zero = json!({
            "ok": false,
            "strokes_drawn": 0,
            "strokes_requested": 3,
            "error": "blocked by protected HUD/overlay area at norm [850, 40]"
        });
        assert!(!draw_path_failed_with_partial_mutation(
            Some(&hud_blocked_zero),
            false
        ));
        assert!(draw_path_failed_with_partial_mutation(
            Some(&hud_blocked_zero),
            true
        ));
        assert!(!draw_path_failed_with_partial_mutation(None, false));
    }

    #[test]
    fn saved_window_shot_bg_compaction_cas_preserves_on_failure_and_clears_on_success_and_reset() {
        let mut session = AgentSession::new();
        assert!(!session.has_saved_window_shot());

        let win = WindowInfo {
            id: "100".into(),
            pid: 100,
            start: "1".into(),
            exe: "paint.exe".into(),
            bounds: Some("0,0,1200,800".into()),
            ..Default::default()
        };
        session.turn_seq = 3;
        session.history.push(json!({
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                {"type": "text", "text": "[LIVE SCREENSHOT #1]"}
            ]
        }));
        session.saved_window_shot = Some(SavedWindowShot {
            window: win.clone(),
            window_size: (1200, 800),
            history_image: (0, 0),
            captured_at: Instant::now(),
        });
        assert!(session.has_saved_window_shot());
        assert_eq!(
            session.saved_window_shot().map(|s| s.window_size),
            Some((1200, 800))
        );

        // Stale CAS failure (turn_seq mismatch) MUST preserve active saved_window_shot.
        assert!(!session.commit_post_turn_bg_compaction(
            2,
            AgentSlot::B,
            vec![json!({"role": "user", "content": "stale"})]
        ));
        assert!(session.has_saved_window_shot());
        assert_eq!(
            session.saved_window_shot().map(|s| s.history_image),
            Some((0, 0))
        );

        // Matching CAS success replaces history and MUST clear saved_window_shot.
        assert!(session.commit_post_turn_bg_compaction(
            3,
            AgentSlot::B,
            vec![json!({"role": "user", "content": "[Prior turn screenshot omitted]"})]
        ));
        assert!(!session.has_saved_window_shot());
        assert!(session.saved_window_shot().is_none());

        // reset() clears saved_window_shot while preserving configured soft TTL override.
        session.set_saved_window_shot_soft_ttl(Duration::from_secs(15));
        session.saved_window_shot = Some(SavedWindowShot {
            window: win,
            window_size: (1200, 800),
            history_image: (0, 0),
            captured_at: Instant::now(),
        });
        assert!(session.has_saved_window_shot());
        session.reset();
        assert!(!session.has_saved_window_shot());
        assert_eq!(session.saved_window_shot_soft_ttl(), Duration::from_secs(15));
    }

    #[test]
    fn non_url_gui_typing_call_allows_navigation_and_blocks_form_fabrication() {
        assert!(!is_non_url_gui_typing_call(
            "paste_text",
            &json!({"text": "http://127.0.0.1:8080/", "submit": true})
        ));
        assert!(!is_non_url_gui_typing_call(
            "click_point",
            &json!({"x": 300, "y": 400, "refine": false})
        ));
        assert!(!is_non_url_gui_typing_call(
            "send_keys",
            &json!({"chords": [{"key": "t", "mods": ["ctrl"]}]})
        ));
        assert!(is_non_url_gui_typing_call(
            "paste_text",
            &json!({"text": "Alice"})
        ));
        assert!(is_non_url_gui_typing_call(
            "click_point",
            &json!({"x": 300, "y": 400, "refine": false, "text": "Task A"})
        ));
        assert!(is_non_url_gui_typing_call(
            "send_keys",
            &json!({"text": "Benchmark GPU-42"})
        ));
    }

    #[test]
    fn inspect_window_semantic_sig_normalizes_window_filter_and_include_text() {
        let s1 = inspect_window_semantic_sig(
            Some(&json!({"filter": "  HyperLink  ", "full": true})),
            "100",
        );
        let s2 = inspect_window_semantic_sig(
            Some(&json!({"window_id": "100", "include_text": true, "filter": "hyperlink"})),
            "999",
        );
        assert_eq!(s1, "inspect_window|w=100|f=hyperlink|text=true");
        assert_eq!(s1, s2);

        let s_year = inspect_window_semantic_sig(Some(&json!({"filter": "2025"})), "100");
        assert_ne!(s1, s_year);
        let s_no_text =
            inspect_window_semantic_sig(Some(&json!({"include_text": false})), "100");
        let s_with_text = inspect_window_semantic_sig(Some(&json!({})), "100");
        assert_ne!(s_no_text, s_with_text);
        let s_other_win = inspect_window_semantic_sig(
            Some(&json!({"window_id": "200", "filter": "2025"})),
            "100",
        );
        assert_ne!(s_year, s_other_win);

        assert_eq!(
            tool_step_sig("inspect_window", r#"{"filter":" 2025 "}"#, "100"),
            "inspect_window|w=100|f=2025|text=true"
        );
        assert_eq!(
            tool_step_sig("inspect_window", "{malformed", "100"),
            "inspect_window:{malformed"
        );
    }

    #[test]
    fn inspect_window_zero_match_detector_and_schema_vision_gating() {
        let zero_filtered = "window_id=100 title=\"Demo\"\nelements=4 doc_elements=4 matches=0 shown=0 tree_truncated=false output_truncated=false filter_mode=element_substring include_text=true\n";
        assert!(is_filtered_inspect_zero_matches(zero_filtered));
        assert_eq!(inspect_window_output_wid(zero_filtered), "100");
        assert_eq!(inspect_window_output_wid("window_id= title=\"Empty\"\n"), "");

        let zero_unfiltered = "window_id=100 title=\"Demo\"\nelements=0 doc_elements=0 matches=0 shown=0 tree_truncated=false output_truncated=false filter_mode=none include_text=true\n";
        assert!(!is_filtered_inspect_zero_matches(zero_unfiltered));

        let spoofed_body = "window_id=100 title=\"Demo\"\nelements=1 doc_elements=1 matches=1 shown=1 tree_truncated=false output_truncated=false filter_mode=element_substring include_text=true\n[d1] Text \"matches=0 filter_mode=element_substring\"\n";
        assert!(!is_filtered_inspect_zero_matches(spoofed_body));

        let spoofed_title_raw = "window_id=100 title=\"Bad\nmatches=0 filter_mode=element_substring\nTitle\"\nelements=1 doc_elements=1 matches=1 shown=1 tree_truncated=false output_truncated=false filter_mode=element_substring include_text=true\n";
        assert!(
            !is_filtered_inspect_zero_matches(spoofed_title_raw),
            "non-metadata line 2 without elements= prefix must not spoof zero-match detection"
        );

        let formatted_multiline = exec::format_inspect_window_output(
            &UiaTreeSnapshot {
                window_id: "100".into(),
                title: "Bad\nmatches=0 filter_mode=element_substring\r\nTitle".into(),
                bounds: "0,0,1000,1000".into(),
                elements: vec![make_el("d1", "Hyperlink", "Article", true, [10, 10, 100, 30], false)],
                truncated: false,
            },
            "Article",
            true,
            true,
            None,
        );
        assert!(!is_filtered_inspect_zero_matches(&formatted_multiline));

        let formatted_multiline_zero = exec::format_inspect_window_output(
            &UiaTreeSnapshot {
                window_id: "100".into(),
                title: "Bad\nTitle".into(),
                bounds: "0,0,1000,1000".into(),
                elements: vec![make_el("d1", "Hyperlink", "Article", true, [10, 10, 100, 30], false)],
                truncated: false,
            },
            "missing",
            true,
            true,
            None,
        );
        assert!(is_filtered_inspect_zero_matches(&formatted_multiline_zero));

        let n_vis = format_repeated_empty_inspect_nudge(true, None);
        assert!(n_vis.contains("inspect_window(include_text=true)"));
        assert!(n_vis.contains("screenshot(full_screen=false)"));
        assert!(!n_vis.contains("same captured snapshot"));

        let n_bg = format_repeated_empty_inspect_nudge(true, Some("200"));
        assert!(n_bg.contains("inspect_window(window_id=\"200\", include_text=true)"));
        assert!(n_bg.contains("screenshot(window_id=\"200\", full_screen=false)"));

        let n_novis = format_repeated_empty_inspect_nudge(false, Some("200"));
        assert!(n_novis.contains("inspect_window(window_id=\"200\", include_text=true)"));
        assert!(!n_novis.to_ascii_lowercase().contains("screenshot"));

        let desc_for = |vision: bool| -> String {
            agent_tools_schema(false, vision, false)
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["function"]["name"] == "inspect_window")
                .unwrap()["function"]["description"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let d_vis = desc_for(true);
        let d_novis = desc_for(false);
        assert!(d_vis.contains("individual element"));
        assert!(d_vis.contains("Hyperlink"));
        assert!(d_vis.contains("tree_truncated=true"));
        assert!(d_vis.contains("does not expand"));
        assert!(d_vis.contains("screenshot(full_screen=false)"));
        assert!(d_novis.contains("individual element"));
        assert!(d_novis.contains("Hyperlink"));
        assert!(d_novis.contains("tree_truncated=true"));
        assert!(d_novis.contains("does not expand"));
        assert!(
            !d_novis.to_ascii_lowercase().contains("screenshot"),
            "vision-disabled tool schema must not suggest screenshot: {}",
            d_novis
        );

        // Error window ID normalization must trim whitespace consistently with execution.
        assert_eq!(
            resolve_tool_error_window_id(Some(&json!({"window_id": " 200 "})), None, "100"),
            "200"
        );
        assert_eq!(
            resolve_tool_error_window_id(Some(&json!({"window_id": "   "})), None, " 100 "),
            "100"
        );

        // Period-2 inspect_window oscillation catches A,B,A,B,A,B with unchanged outputs,
        // while allowing distinct searches or changed outputs.
        use std::collections::VecDeque;
        let mk = |items: &[(&str, &str)]| -> VecDeque<(String, String)> {
            items
                .iter()
                .map(|(s, o)| (s.to_string(), o.to_string()))
                .collect()
        };
        assert!(detect_inspect_window_oscillation(&mk(&[
            ("a", "out_a"),
            ("b", "out_b"),
            ("a", "out_a"),
            ("b", "out_b"),
            ("a", "out_a"),
            ("b", "out_b"),
        ])));
        assert!(!detect_inspect_window_oscillation(&mk(&[
            ("a", "out_a"),
            ("b", "out_b"),
            ("a", "out_a"),
            ("b", "out_b"),
            ("a", "out_a_changed"),
            ("b", "out_b"),
        ])));
        assert!(!detect_inspect_window_oscillation(&mk(&[
            ("a", "out"),
            ("b", "out"),
            ("c", "out"),
            ("d", "out"),
            ("e", "out"),
            ("f", "out"),
        ])));
        // Period-4 unchanged loop A,B,C,D,A,B,C is caught at step 7 while changing outputs remain exempt.
        assert!(!detect_inspect_window_oscillation(&mk(&[
            ("a", "out"),
            ("b", "out"),
            ("c", "out"),
            ("d", "out"),
            ("a", "out"),
            ("b", "out"),
        ])));
        assert!(detect_inspect_window_oscillation(&mk(&[
            ("a", "out"),
            ("b", "out"),
            ("c", "out"),
            ("d", "out"),
            ("a", "out"),
            ("b", "out"),
            ("c", "out"),
        ])));
        assert!(!detect_inspect_window_oscillation(&mk(&[
            ("a", "out1"),
            ("b", "out1"),
            ("c", "out1"),
            ("d", "out1"),
            ("a", "out2"),
            ("b", "out2"),
            ("c", "out2"),
        ])));
        // Recovering to an earlier output after a changed observation (A:rows -> A:empty -> B,C,B,C -> A:rows)
        // must compare against the MOST RECENT observation of A (empty != rows) and NOT false-stop.
        assert!(!detect_inspect_window_oscillation(&mk(&[
            ("a", "rows"),
            ("a", "empty"),
            ("b", "zero"),
            ("c", "zero"),
            ("b", "zero"),
            ("c", "zero"),
            ("a", "rows"),
        ])));

        // Scroll -> inspect_window x5 with changing output hashes is NOT stuck;
        // unchanged output hashes across the last 3 cycles IS stuck.
        let mk_scroll_inspect_recs = |pairs: &[(&str, &str)]| -> Vec<CycleStepRecord> {
            pairs
                .iter()
                .flat_map(|(flt, hash)| {
                    [
                        CycleStepRecord {
                            tool: "scroll".into(),
                            semantic_sig: "scroll|w=100|d=down|l=4".into(),
                            window_id: "100".into(),
                            had_change: false,
                            ui_or_title_changed: false,
                            succeeded: true,
                            state_digest: None,
                        },
                        CycleStepRecord {
                            tool: "inspect_window".into(),
                            semantic_sig: format!(
                                "inspect_window|w=100|f={flt}|text=true|out={hash}"
                            ),
                            window_id: "100".into(),
                            had_change: false,
                            ui_or_title_changed: false,
                            succeeded: true,
                            state_digest: None,
                        },
                    ]
                })
                .collect()
        };
        let changing_scroll_recs = mk_scroll_inspect_recs(&[
            ("", "0000000000000000"),
            ("", "0000000000000001"),
            ("", "0000000000000002"),
            ("", "0000000000000003"),
            ("", "0000000000000004"),
        ]);
        assert!(!detect_stuck_scroll_inspect_cycle(&changing_scroll_recs));
        let stuck_scroll_recs = mk_scroll_inspect_recs(&[
            ("", "0000000000000001"),
            ("", "0000000000000001"),
            ("", "0000000000000001"),
            ("", "0000000000000001"),
            ("", "0000000000000001"),
        ]);
        assert!(detect_stuck_scroll_inspect_cycle(&stuck_scroll_recs));
        let stuck_alt_scroll_recs = mk_scroll_inspect_recs(&[
            ("a", "0000000000000001"),
            ("b", "0000000000000001"),
            ("a", "0000000000000001"),
            ("b", "0000000000000001"),
            ("a", "0000000000000001"),
        ]);
        assert!(detect_stuck_scroll_inspect_cycle(&stuck_alt_scroll_recs));
        let changing_alt_scroll_recs = mk_scroll_inspect_recs(&[
            ("a", "0000000000000000"),
            ("b", "0000000000000001"),
            ("a", "0000000000000002"),
            ("b", "0000000000000003"),
            ("a", "0000000000000004"),
        ]);
        assert!(!detect_stuck_scroll_inspect_cycle(&changing_alt_scroll_recs));
        let stuck_tri_scroll_recs = mk_scroll_inspect_recs(&[
            ("a", "0000000000000001"),
            ("b", "0000000000000001"),
            ("c", "0000000000000001"),
            ("a", "0000000000000001"),
            ("b", "0000000000000001"),
            ("c", "0000000000000001"),
        ]);
        assert!(detect_stuck_scroll_inspect_cycle(&stuck_tri_scroll_recs));
        let changing_tri_scroll_recs = mk_scroll_inspect_recs(&[
            ("a", "0000000000000000"),
            ("b", "0000000000000001"),
            ("c", "0000000000000002"),
            ("a", "0000000000000003"),
            ("b", "0000000000000004"),
            ("c", "0000000000000005"),
        ]);
        assert!(!detect_stuck_scroll_inspect_cycle(&changing_tri_scroll_recs));
        // Scroll loop where A changes rows -> empty -> rows must compare against most recent A (empty != rows).
        let recovered_scroll_recs = mk_scroll_inspect_recs(&[
            ("a", "0000000000000001"),
            ("a", "0000000000000002"),
            ("b", "0000000000000000"),
            ("c", "0000000000000000"),
            ("b", "0000000000000000"),
            ("c", "0000000000000000"),
            ("a", "0000000000000001"),
        ]);
        assert!(!detect_stuck_scroll_inspect_cycle(&recovered_scroll_recs));
    }

    #[test]
    fn launch_turn_evidence_is_order_independent_and_distinguishes_recycled_window_ids() {
        let win = |id: &str, pid: u32, start: &str, name: &str| WindowInfo {
            id: id.into(),
            pid,
            start: start.into(),
            exe: format!("C:\\Apps\\{}.exe", name),
            name: name.into(),
            title: name.into(),
            ..Default::default()
        };
        let a_fresh = win("810", 81, "s1", "AppA");
        let a_recycled = win("810", 99, "s2", "AppA");
        let b_reused = win("800", 80, "s0", "DrawApp");

        // Order 1: fresh A then reused B -> unresolved B remains guarded
        let mut ev1 = LaunchTurnEvidence::default();
        ev1.record(Some(&a_fresh), Some(false), Some(true));
        ev1.record(Some(&b_reused), Some(true), Some(false));
        assert_eq!(ev1.effective_state(), (Some(true), Some(false)));

        // Order 2 (reverse): reused B then fresh A -> unresolved B STILL remains guarded!
        let mut ev2 = LaunchTurnEvidence::default();
        ev2.record(Some(&b_reused), Some(true), Some(false));
        ev2.record(Some(&a_fresh), Some(false), Some(true));
        assert_eq!(ev2.effective_state(), (Some(true), Some(false)));

        // Same freshly created window re-launched -> stays confirmed fresh
        let mut ev3 = LaunchTurnEvidence::default();
        ev3.record(Some(&a_fresh), Some(false), Some(true));
        ev3.record(Some(&a_fresh), Some(true), Some(true));
        assert_eq!(ev3.effective_state(), (Some(false), Some(true)));

        // Recycled HWND with different PID/start for same app -> NOT treated as same fresh instance!
        let mut ev4 = LaunchTurnEvidence::default();
        ev4.record(Some(&a_fresh), Some(false), Some(true));
        ev4.record(Some(&a_recycled), Some(true), Some(true));
        assert_eq!(ev4.effective_state(), (Some(true), Some(true)));

        // Reused A (unfocused), reused B (focused), reused A (unfocused) -> must NOT fabricate Some(true) focus!
        let mut ev5 = LaunchTurnEvidence::default();
        ev5.record(Some(&a_fresh), Some(true), Some(false));
        ev5.record(Some(&b_reused), Some(true), Some(true));
        ev5.record(Some(&a_fresh), Some(true), Some(false));
        assert_eq!(ev5.effective_state(), (Some(true), Some(false)));
    }

    #[test]
    fn non_launch_action_tool_succeeded_rejects_failures_cancellations_noops_and_failed_overlay() {
        assert!(!non_launch_action_tool_succeeded(
            "launch_app",
            false,
            r#"{"ok":true}"#,
            Some(&json!({"ok": true}))
        ));
        assert!(!non_launch_action_tool_succeeded(
            "send_keys",
            true,
            r#"{"ok":true}"#,
            Some(&json!({"ok": true}))
        ));
        // Explicit ok:false takes precedence even if accepted:true is present
        assert!(!non_launch_action_tool_succeeded(
            "delegate_worker",
            false,
            r#"{"ok":false,"accepted":true}"#,
            Some(&json!({"ok": false, "accepted": true}))
        ));
        assert!(!non_launch_action_tool_succeeded(
            "click_point",
            false,
            r#"{"ok":false,"cancelled_by_user":true}"#,
            Some(&json!({"ok": false, "cancelled_by_user": true}))
        ));
        assert!(!non_launch_action_tool_succeeded(
            "drag_point",
            false,
            r#"{"ok":true,"no_op":true,"already_aligned":true}"#,
            Some(&json!({"ok": true, "no_op": true, "already_aligned": true}))
        ));
        assert!(!non_launch_action_tool_succeeded(
            "desktop_overlay",
            false,
            "当前无法捕获整个桌面画面，未能处理弹窗，请手动关闭。",
            None
        ));
        assert!(non_launch_action_tool_succeeded(
            "desktop_overlay",
            false,
            "已在桌面点击「关闭」，目标弹窗已关闭。",
            None
        ));
        assert!(non_launch_action_tool_succeeded(
            "send_keys",
            false,
            r#"{"ok":true}"#,
            Some(&json!({"ok": true}))
        ));
        assert!(non_launch_action_tool_succeeded(
            "delegate_worker",
            false,
            r#"{"async":true,"accepted":true}"#,
            Some(&json!({"async": true, "accepted": true}))
        ));
    }

    #[test]
    fn describe_agent_tool_step_formats_send_keys_chords_clearly() {
        let (_, bare_a) = describe_agent_tool_step(
            "send_keys",
            &json!({
                "chords": [
                    {"key": "l", "mods": ["ctrl"]},
                    {"key": "a"},
                    {"key": "delete"}
                ]
            }),
        );
        assert_eq!(bare_a, "快捷键 · Ctrl+L → A → Delete");

        let (_, ctrl_a) = describe_agent_tool_step(
            "send_keys",
            &json!({
                "chords": [
                    {"key": "l", "mods": ["ctrl"]},
                    {"key": "a", "mods": ["ctrl"]},
                    {"key": "delete"}
                ]
            }),
        );
        assert_eq!(ctrl_a, "快捷键 · Ctrl+L → Ctrl+A → Delete");

        let (_, repeated) = describe_agent_tool_step(
            "send_keys",
            &json!({
                "chords": [{"key": "backspace", "repeat": 8}]
            }),
        );
        assert_eq!(repeated, "快捷键 · Backspace×8");

        let (_, folded_repeat) = describe_agent_tool_step(
            "send_keys",
            &json!({
                "chords": ["ctrl", {"key": "a", "repeat": 2}]
            }),
        );
        assert_eq!(folded_repeat, "快捷键 · Ctrl+A → A");

        let (_, truncated) = describe_agent_tool_step(
            "send_keys",
            &json!({
                "chords": [
                    {"key": "l", "mods": ["ctrl"]},
                    {"key": "a", "mods": ["ctrl"]},
                    {"key": "delete"},
                    {"key": "tab"},
                    {"key": "enter"}
                ]
            }),
        );
        assert_eq!(truncated, "快捷键 · Ctrl+L → Ctrl+A → Delete → Tab … (+1)");

        let (_, text_only) =
            describe_agent_tool_step("send_keys", &json!({"text": "https://example.com"}));
        assert_eq!(text_only, "输入按键 · 「https://example.co…」");
    }

    #[test]
    fn cycle_guard_catches_unverified_paste_oscillation_and_allows_verified_paste_tab() {
        // Alternating unverified `paste_text("A") / paste_text("B")` x3 -> Nudge at step 6
        let mut unverified_alt: Vec<CycleStepRecord> = Vec::new();
        for _ in 0..3 {
            unverified_alt.push(make_cycle_rec(
                "paste_text",
                json!({"text": "A", "submit": false}),
                "100",
                false,
                false,
                true,
                None,
            ));
            unverified_alt.push(make_cycle_rec(
                "paste_text",
                json!({"text": "B", "submit": false}),
                "100",
                false,
                false,
                true,
                None,
            ));
        }
        assert!(matches!(
            detect_stuck_cycle(&unverified_alt, 0, None),
            CycleDecision::Nudge { period: 2, .. }
        ));

        // 6 distinct unverified pastes must NOT trip cycle detection
        let distinct: Vec<CycleStepRecord> = (1..=6)
            .map(|i| {
                make_cycle_rec(
                    "paste_text",
                    json!({"text": format!("row-{i}"), "submit": false}),
                    "100",
                    false,
                    false,
                    true,
                    None,
                )
            })
            .collect();
        assert_eq!(detect_stuck_cycle(&distinct, 0, None), CycleDecision::Continue);

        // Verified `paste_text("x") -> Tab` x3 must remain Continue (no premature stop)
        let mut verified_pt: Vec<CycleStepRecord> = Vec::new();
        for _ in 0..3 {
            verified_pt.push(make_cycle_rec(
                "paste_text",
                json!({"text": "x", "submit": false}),
                "100",
                true,
                false,
                true,
                None,
            ));
            verified_pt.push(make_cycle_rec(
                "send_keys",
                json!({"chords": [{"key": "tab"}]}),
                "100",
                false,
                false,
                true,
                None,
            ));
        }
        // Verified `paste_text("x") -> Tab` x3 must remain Continue even when Tab bumps
        // `total_no_change_streak` to 1 (no premature stop)
        assert_eq!(
            detect_stuck_cycle(&verified_pt, 1, None),
            CycleDecision::Continue
        );

        // Unverified `paste_text("x") -> Tab` x3 triggers Nudge -> Stop
        let mut unverified_pt: Vec<CycleStepRecord> = Vec::new();
        for _ in 0..3 {
            unverified_pt.push(make_cycle_rec(
                "paste_text",
                json!({"text": "x", "submit": false}),
                "100",
                false,
                false,
                true,
                None,
            ));
            unverified_pt.push(make_cycle_rec(
                "send_keys",
                json!({"chords": [{"key": "tab"}]}),
                "100",
                false,
                false,
                true,
                None,
            ));
        }
        assert!(matches!(
            detect_stuck_cycle(&unverified_pt, 6, None),
            CycleDecision::Nudge { period: 2, .. }
        ));

        // Normalized inline `{"key":"Ctrl+R"}` must still be caught by reload spam guard,
        // while `Win+R` (Windows Run dialog) and `Ctrl+Alt+R` must NOT be misclassified.
        assert!(is_browser_reload_send_keys(
            &json!({"chords": [{"key": "Ctrl+R"}]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "Win+R"}]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "r", "mods": ["ctrl", "alt"]}]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "Cmd+C"}, {"key": "Win+R"}]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "Cmd+Return"}, {"key": "Win+R"}]})
        ));
        assert!(!is_browser_reload_send_keys(
            &json!({"chords": [{"key": "Cmd+Right"}, {"key": "Win+R"}]})
        ));
        assert!(is_browser_reload_send_keys(
            &json!({"chords": ["command", "r"]})
        ));
        assert!(is_browser_reload_send_keys(
            &json!({"chords": [{"key": "Command+R"}]})
        ));
        // Verified `paste_text("x") -> Ctrl+Z` undo loop must NOT be exempted from cycle guard
        let mut paste_undo: Vec<CycleStepRecord> = Vec::new();
        for _ in 0..3 {
            paste_undo.push(make_cycle_rec(
                "paste_text",
                json!({"text": "x", "submit": false}),
                "100",
                true,
                false,
                true,
                None,
            ));
            paste_undo.push(make_cycle_rec(
                "send_keys",
                json!({"chords": [{"key": "z", "mods": ["ctrl"]}]}),
                "100",
                false,
                false,
                true,
                None,
            ));
        }
        assert!(matches!(
            detect_stuck_cycle(&paste_undo, 1, None),
            CycleDecision::Nudge { period: 2, .. }
        ));
    }

    #[test]
    fn warmup_seed_echo_detector_catches_boilerplates_and_spares_greetings_and_answers() {
        let task = "打开本地论文页 http://127.0.0.1:8080/ 筛选 2025 年后的 KV 论文并保存到 reading_list.md。";
        assert!(looks_like_warmup_echo_reply(
            task,
            "已启动助手，准备就绪。",
            Some("已启动助手，准备就绪。")
        ));
        assert!(looks_like_warmup_echo_reply(task, "已启动助手，准备就绪。", None));
        assert!(looks_like_warmup_echo_reply(task, "Ready.", None));
        assert!(looks_like_warmup_echo_reply(
            task,
            "Desktop assistant ready to assist.",
            None
        ));
        assert!(looks_like_warmup_echo_reply(
            task,
            "Custom model ack",
            Some("Custom model ack.")
        ));

        // Must NOT trigger on greetings/pings or genuine answers
        assert!(!looks_like_warmup_echo_reply("你好", "已启动助手，准备就绪。", None));
        assert!(!looks_like_warmup_echo_reply("在吗？", "准备就绪。", None));
        assert!(!looks_like_warmup_echo_reply(
            "12 加 34 等于多少？",
            "12 + 34 = 46。",
            Some("已启动助手，准备就绪。")
        ));
    }

    #[test]
    fn stale_duplicate_drag_allows_distinct_stacked_target_in_vacated_slot() {
        let prev = Some((normalize_drag_target("Card-A"), 213, 350, 500, 350, 500, 350));
        // Repeating the exact same target at identical pre-move coordinates is blocked
        assert_eq!(
            is_stale_duplicate_drag(prev.as_ref(), "Card-A", 213, 350, 500, 350),
            Some((500, 350))
        );
        // Dragging a DIFFERENT card that shifted up into the vacated (213, 350) slot is allowed
        assert_eq!(
            is_stale_duplicate_drag(prev.as_ref(), "Card-B", 213, 350, 500, 350),
            None
        );
    }

    #[test]
    fn spurious_json_error_detector_catches_fabricated_api_errors_only() {
        assert!(looks_like_spurious_json_error_reply(
            r#"{"message":"The system encountered an unexpected error during processing. Please try again."}"#
        ));
        assert!(looks_like_spurious_json_error_reply(
            r#"{"error":{"code":404,"message":"Workspace bootstrap task still running; please retry after a short wait.","type":"invalid_request_error"}}"#
        ));
        assert!(!looks_like_spurious_json_error_reply(
            r#"{"status":"ok","count":3}"#
        ));
        assert!(!looks_like_spurious_json_error_reply(
            "已完成任务，结果已保存。"
        ));
    }

    #[test]
    fn false_cancel_detector_catches_spurious_cancel_but_preserves_real_aborts() {
        let task = "把 /tmp/work/figure_raw.png 中心区域用红框标一下，另存为 /tmp/work/annotated_figure.png，原图别改。";
        assert!(looks_like_false_cancel_reply(
            task,
            "好的，已取消，未执行桌面操作。"
        ));
        assert!(looks_like_false_cancel_reply(
            task,
            "（环境对话，已忽略，未执行操作。）"
        ));
        // Real user cancellations and short ambient chatter must NOT be rejected
        assert!(!looks_like_false_cancel_reply(
            "算了，不用了",
            "好的，已取消，未执行桌面操作。"
        ));
        assert!(!looks_like_false_cancel_reply(
            "Cancel that, never mind.",
            "Cancelled without modifying desktop."
        ));
        assert!(!looks_like_false_cancel_reply(
            "你中午吃啥",
            "（环境对话，已忽略，未执行操作。）"
        ));
    }

    #[test]
    fn format_llm_call_error_distinguishes_cloud_local_auth_and_offline() {
        let auth = format_llm_call_error("https://api.deepseek.com", "HTTP 401 Unauthorized");
        assert!(auth.starts_with("云端模型调用中断："));
        assert!(auth.contains("API Key"));

        let offline = format_llm_call_error(
            "http://127.0.0.1:18200",
            "tcp connect error: Connection refused (os error 111)",
        );
        assert!(offline.starts_with("本地模型调用中断："));
        assert!(offline.contains("kv-dive doctor"));
    }

    #[test]
    fn spreadsheet_pre_write_focus_guard_helpers_catch_blind_entry_without_false_positives() {
        assert!(arg_looks_like_spreadsheet_path(r"C:\Temp\order_sheet.xlsx"));
        assert!(arg_looks_like_spreadsheet_path("/tmp/budget.ods"));
        assert!(!arg_looks_like_spreadsheet_path("/tmp/report.docx"));
        assert!(args_for_spreadsheet_launch(r#"{"name":"C:\\Temp\\q4_sales.xlsx"}"#));
        assert!(!args_for_spreadsheet_launch(r#"{"name":"Notepad"}"#));
        assert!(prompt_explicitly_mentions_a1("把 A1 改成 Total"));
        assert!(!prompt_explicitly_mentions_a1("把 B4 改成 6399，不要动表头"));
        assert!(!prompt_explicitly_mentions_a1("check A10 and BA1"));
        assert!(is_blind_spreadsheet_value_send_keys(&json!({"text": "6399"})));
        assert!(is_blind_spreadsheet_value_send_keys(&json!({"text": "=SUM(B2:B4)"})));
        assert!(!is_blind_spreadsheet_value_send_keys(&json!({"chords": [{"key": "g", "mods": ["ctrl"]}]})));
        assert!(!is_blind_spreadsheet_value_send_keys(&json!({"text": "^g"})));
    }

    #[test]
    fn mid_task_continuation_narration_guard_catches_filler_without_blocking_summaries() {
        assert!(looks_like_mid_task_continuation_narration(
            "I'll continue the task now."
        ));
        assert!(looks_like_mid_task_continuation_narration(
            "接下来我继续完成剩余步骤。"
        ));
        assert!(!looks_like_mid_task_continuation_narration(
            "已完成全部修改，文件已保存。"
        ));
        assert!(!looks_like_mid_task_continuation_narration(
            "Should I continue the task now?"
        ));
    }
}
