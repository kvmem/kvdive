//! Dual-tier Fast / Strong model & single-server adaptive thinking-budget router (Issue #17).
//!
//! Opt-in routing engine supporting two complementary modes (or both combined):
//! 1. **Dual-Endpoint / Dual-Model Tiering** (`fastModel` / `fastUrl` / `fastApiKey` or
//!    `DIVE_FAST_MODEL` / `DIVE_FAST_URL` / `DIVE_FAST_API_KEY`): routes routine low-ambiguity
//!    execution steps to a compact/fast model while automatically escalating to the primary
//!    strong model on complex initial planning, tool errors, zero-visual-change retries,
//!    visual precision ambiguity, recovery interventions, `final_verify` retries, or high-risk
//!    decisions — and de-escalating cleanly once consecutive verified steps succeed.
//! 2. **Single-Server Adaptive Thinking-Budget Tiering** (`DIVE_TIERED_THINKING=1`): on a
//!    single local model server, drops `thinking_budget` to low (`0` or configured `32`) for
//!    routine high-confidence UI steps and raises `thinking_budget` (`256`–`512`) on step-1
//!    planning, error recovery, or ambiguous visual steps.

use super::{StepThinkingPlan, THINKING_OUTPUT_HEADROOM};
use crate::types::{ThinkingMode, ThinkingSettings, TieredRoutingConfig, MAX_THINKING_BUDGET};
use regex::Regex;
use std::sync::LazyLock;

/// Default low thinking budget on routine steps in single-server tiered thinking mode.
pub const DEFAULT_TIERED_THINK_LOW: u32 = 0;
/// Default high thinking budget on escalated planning/error/recovery steps.
pub const DEFAULT_TIERED_THINK_HIGH: u32 = 384;
/// Elevated high thinking budget for critical recovery / `final_verify` retries.
pub const CRITICAL_TIERED_THINK_HIGH: u32 = 512;
/// Clean verified routine steps required before de-escalating after an error/recovery escalation.
const RECOVERY_DEESCALATE_CLEAN_STEPS: usize = 2;

static COMPLEX_MULTI_STEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:首先|然后|接着|之后|最后|并且|同时|依次|再把|再将|先[^，,。]{2,18}再|(?:^|[\s,，;；])(?:[1-9]\.|[1-9]、|\([1-9]\)|[①②③④⑤])|→|->|\bfirst\b|\bthen\b|\bnext\b|\bfinally\b|\bafter\s+that\b|\band\s+then\b)")
        .unwrap()
});

static CROSS_APP_FILE_OR_WEB_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\.(?:csv|xlsx|ods|docx|odt|pptx|odp|pdf|json|md|txt|html|py)\b|https?://|浏览器|表格|文档|演示文稿|报告|表单|汇总|整理|导出|\bspreadsheet\b|\bdocument\b|\bslides?\b|\bform\b|\breport\b|\bexport\b|\bverify\b)")
        .unwrap()
});

/// Active tiering mode derived from [`TieredRoutingConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierMode {
    Disabled,
    DualModel,
    SingleServerThinking,
    Hybrid,
}

/// Logical execution tier selected for an individual agent loop step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionTier {
    Fast,
    Strong,
}

impl ExecutionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Strong => "strong",
        }
    }
}

/// Structured reason explaining why a step ran on or escalated to the Strong tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationReason {
    InitialComplexPlanning,
    ToolError,
    ZeroVisualChangeRetry,
    VisualPrecisionAmbiguity,
    RecoveryIntervention,
    FinalVerifyFailure,
    HighRiskDecision,
    FastEndpointFallback,
}

impl EscalationReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InitialComplexPlanning => "initial_complex_planning",
            Self::ToolError => "tool_error",
            Self::ZeroVisualChangeRetry => "zero_visual_change_retry",
            Self::VisualPrecisionAmbiguity => "visual_precision_ambiguity",
            Self::RecoveryIntervention => "recovery_intervention",
            Self::FinalVerifyFailure => "final_verify_failure",
            Self::HighRiskDecision => "high_risk_decision",
            Self::FastEndpointFallback => "fast_endpoint_fallback",
        }
    }
}

/// Per-step routing decision produced by [`TieredRouter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepTierDecision {
    pub tier: ExecutionTier,
    /// `true` when this step triggered a fresh escalation into `Strong` (or stayed
    /// escalated because of an active trigger).
    pub escalated: bool,
    pub reason: Option<EscalationReason>,
    /// When `true`, dispatch the LLM request to the configured fast model/endpoint.
    pub use_fast_endpoint: bool,
    /// Optional explicit thinking budget override for single-server adaptive thinking mode:
    /// `Some(0)` -> thinking off, `Some(n)` -> bounded thinking with `n` tokens, `None` -> untouched.
    pub thinking_budget_override: Option<u32>,
}

/// Snapshot of runtime signals evaluated by [`TieredRouter::decide_step`].
#[derive(Debug, Clone, Default)]
pub struct StepRoutingContext<'a> {
    pub step_index: usize,
    pub prompt: &'a str,
    pub other_windows_count: usize,
    pub visual_only_window: bool,
    pub had_tool_error: bool,
    pub no_change_streak: usize,
    pub visual_noop_streak: usize,
    pub missing_crop_streak: usize,
    pub zoom_or_precision_step: bool,
    pub recovery_triggered: bool,
    pub final_verify_failed: bool,
    pub high_risk_detected: bool,
}

/// Telemetry counters accumulated by [`TieredRouter`] over a turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TierTelemetrySnapshot {
    pub tier_fast_calls: usize,
    pub tier_strong_calls: usize,
    pub tier_escalations: usize,
}

/// Stateful per-turn router coordinating dual-model endpoint switching and/or
/// single-server adaptive thinking-budget tiering with clean de-escalation hysteresis.
#[derive(Debug, Clone)]
pub struct TieredRouter {
    mode: TierMode,
    low_think_budget: u32,
    high_think_budget: u32,
    current_tier: ExecutionTier,
    hold_reason: Option<EscalationReason>,
    clean_routine_streak: usize,
    fast_calls: usize,
    strong_calls: usize,
    escalations: usize,
}

impl TieredRouter {
    pub fn from_config(cfg: &TieredRoutingConfig) -> Self {
        let dual = cfg.is_dual_model_enabled();
        let thinking = cfg.tiered_thinking;
        let mode = match (dual, thinking) {
            (false, false) => TierMode::Disabled,
            (true, false) => TierMode::DualModel,
            (false, true) => TierMode::SingleServerThinking,
            (true, true) => TierMode::Hybrid,
        };
        let low_think_budget = cfg
            .tiered_think_low
            .unwrap_or(DEFAULT_TIERED_THINK_LOW)
            .min(64);
        let high_think_budget = cfg
            .tiered_think_high
            .unwrap_or(DEFAULT_TIERED_THINK_HIGH)
            .clamp(128, 4096);
        Self {
            mode,
            low_think_budget,
            high_think_budget,
            current_tier: ExecutionTier::Fast,
            hold_reason: None,
            clean_routine_streak: 0,
            fast_calls: 0,
            strong_calls: 0,
            escalations: 0,
        }
    }

    pub fn mode(&self) -> TierMode {
        self.mode
    }

    pub fn is_enabled(&self) -> bool {
        self.mode != TierMode::Disabled
    }

    pub fn current_tier(&self) -> ExecutionTier {
        self.current_tier
    }

    pub fn telemetry(&self) -> TierTelemetrySnapshot {
        TierTelemetrySnapshot {
            tier_fast_calls: self.fast_calls,
            tier_strong_calls: self.strong_calls,
            tier_escalations: self.escalations,
        }
    }

    /// Choose execution tier and optional thinking-budget override for the next LLM step.
    pub fn decide_step(&mut self, ctx: &StepRoutingContext<'_>) -> StepTierDecision {
        if self.mode == TierMode::Disabled {
            return StepTierDecision {
                tier: ExecutionTier::Strong,
                escalated: false,
                reason: None,
                use_fast_endpoint: false,
                thinking_budget_override: None,
            };
        }

        let fresh_trigger = detect_escalation_trigger(ctx);
        let (tier, escalated, reason) = if let Some(trigger) = fresh_trigger {
            let is_new_escalation =
                self.current_tier != ExecutionTier::Strong || self.hold_reason != Some(trigger);
            self.current_tier = ExecutionTier::Strong;
            self.hold_reason = Some(trigger);
            self.clean_routine_streak = 0;
            if is_new_escalation {
                self.escalations += 1;
            }
            (ExecutionTier::Strong, is_new_escalation, Some(trigger))
        } else if self.current_tier == ExecutionTier::Strong {
            let required_clean = match self.hold_reason {
                Some(EscalationReason::InitialComplexPlanning) => 1,
                _ => RECOVERY_DEESCALATE_CLEAN_STEPS,
            };
            if self.clean_routine_streak >= required_clean {
                self.current_tier = ExecutionTier::Fast;
                self.hold_reason = None;
                (ExecutionTier::Fast, false, None)
            } else {
                (ExecutionTier::Strong, false, self.hold_reason)
            }
        } else {
            (ExecutionTier::Fast, false, None)
        };

        let use_fast_endpoint = matches!(self.mode, TierMode::DualModel | TierMode::Hybrid)
            && tier == ExecutionTier::Fast;

        let thinking_budget_override =
            if matches!(self.mode, TierMode::SingleServerThinking | TierMode::Hybrid) {
                match tier {
                    ExecutionTier::Fast => Some(self.low_think_budget),
                    ExecutionTier::Strong => {
                        let critical = matches!(
                            reason,
                            Some(
                                EscalationReason::RecoveryIntervention
                                    | EscalationReason::FinalVerifyFailure
                                    | EscalationReason::HighRiskDecision
                            )
                        );
                        let budget = if critical {
                            self.high_think_budget.max(CRITICAL_TIERED_THINK_HIGH)
                        } else {
                            self.high_think_budget
                        };
                        Some(budget.min(MAX_THINKING_BUDGET))
                    }
                }
            } else {
                None
            };

        StepTierDecision {
            tier,
            escalated,
            reason,
            use_fast_endpoint,
            thinking_budget_override,
        }
    }

    /// Record that an LLM call completed on the given tier.
    pub fn record_llm_call(&mut self, tier: ExecutionTier) {
        if self.mode == TierMode::Disabled {
            return;
        }
        match tier {
            ExecutionTier::Fast => self.fast_calls += 1,
            ExecutionTier::Strong => self.strong_calls += 1,
        }
    }

    /// Record a transparent fallback from the fast endpoint to the primary strong endpoint
    /// (e.g. fast endpoint unreachable or rejected vision input).
    pub fn record_fast_endpoint_fallback(&mut self) {
        if self.mode == TierMode::Disabled {
            return;
        }
        self.current_tier = ExecutionTier::Strong;
        self.hold_reason = Some(EscalationReason::FastEndpointFallback);
        self.clean_routine_streak = 0;
        self.escalations += 1;
    }

    /// Feed back tool execution outcome so `Strong` tier cleanly de-escalates back to `Fast`
    /// once verified forward progress resumes on routine UI steps.
    pub fn record_step_outcome(&mut self, succeeded: bool, verified_progress: bool) {
        if self.mode == TierMode::Disabled {
            return;
        }
        if succeeded && verified_progress {
            self.clean_routine_streak = self.clean_routine_streak.saturating_add(1);
        } else {
            self.clean_routine_streak = 0;
        }
    }
}

/// Determine whether a prompt requires strong initial planning on step 0.
pub fn is_complex_multi_app_prompt(prompt: &str, other_windows_count: usize) -> bool {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return false;
    }
    let chars = trimmed.chars().count();
    let multi_step = COMPLEX_MULTI_STEP_RE.is_match(trimmed);
    let cross_app_hits = CROSS_APP_FILE_OR_WEB_RE.find_iter(trimmed).count();

    if multi_step && (cross_app_hits >= 1 || chars >= 36) {
        return true;
    }
    if cross_app_hits >= 2 {
        return true;
    }
    if chars >= 90 && (multi_step || other_windows_count >= 2) {
        return true;
    }
    false
}

fn detect_escalation_trigger(ctx: &StepRoutingContext<'_>) -> Option<EscalationReason> {
    if ctx.high_risk_detected {
        return Some(EscalationReason::HighRiskDecision);
    }
    if ctx.final_verify_failed {
        return Some(EscalationReason::FinalVerifyFailure);
    }
    if ctx.recovery_triggered {
        return Some(EscalationReason::RecoveryIntervention);
    }
    if ctx.had_tool_error {
        return Some(EscalationReason::ToolError);
    }
    if ctx.no_change_streak >= 1 || ctx.visual_noop_streak >= 1 {
        return Some(EscalationReason::ZeroVisualChangeRetry);
    }
    if ctx.zoom_or_precision_step || ctx.missing_crop_streak >= 1 {
        return Some(EscalationReason::VisualPrecisionAmbiguity);
    }
    if ctx.step_index == 0
        && (ctx.visual_only_window
            || is_complex_multi_app_prompt(ctx.prompt, ctx.other_windows_count))
    {
        return Some(EscalationReason::InitialComplexPlanning);
    }
    None
}

/// Apply an optional single-server tiered thinking-budget override onto a [`StepThinkingPlan`],
/// respecting explicit user overrides (`ThinkingMode::Off` and `ThinkingMode::Server`).
pub(crate) fn apply_tiered_thinking_override(
    base_plan: StepThinkingPlan,
    settings: &ThinkingSettings,
    base_max_toks: u32,
    budget_override: Option<u32>,
) -> StepThinkingPlan {
    let Some(budget) = budget_override else {
        return base_plan;
    };
    if matches!(settings.mode, ThinkingMode::Off | ThinkingMode::Server) {
        return base_plan;
    }
    if budget == 0 {
        StepThinkingPlan {
            enable_thinking: Some(false),
            reasoning_budget_tokens: None,
            reasoning_effort: None,
            max_tokens: base_max_toks,
            consumed_adaptive_slot: false,
            thinking_active: false,
        }
    } else {
        let clamped = budget.min(MAX_THINKING_BUDGET);
        let max_tokens = base_max_toks
            .max(clamped.saturating_add(THINKING_OUTPUT_HEADROOM))
            .min(MAX_THINKING_BUDGET);
        let eff_budget = clamped
            .min(max_tokens.saturating_sub(THINKING_OUTPUT_HEADROOM))
            .max(1);
        StepThinkingPlan {
            enable_thinking: Some(true),
            reasoning_budget_tokens: Some(eff_budget),
            reasoning_effort: settings.effort.clone(),
            max_tokens,
            consumed_adaptive_slot: false,
            thinking_active: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dual_cfg() -> TieredRoutingConfig {
        TieredRoutingConfig {
            fast_model: Some("compact-vlm-7b".into()),
            fast_url: Some("http://127.0.0.1:18210".into()),
            fast_api_key: None,
            fast_api_mode: None,
            tiered_thinking: false,
            tiered_think_low: None,
            tiered_think_high: None,
        }
    }

    fn single_thinking_cfg() -> TieredRoutingConfig {
        TieredRoutingConfig {
            tiered_thinking: true,
            ..Default::default()
        }
    }

    #[test]
    fn disabled_mode_when_no_fast_endpoint_or_tiered_thinking() {
        let mut r = TieredRouter::from_config(&TieredRoutingConfig::default());
        assert_eq!(r.mode(), TierMode::Disabled);
        assert!(!r.is_enabled());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "scroll down",
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert!(!d.use_fast_endpoint);
        assert!(!d.escalated);
        assert_eq!(d.thinking_budget_override, None);
    }

    #[test]
    fn dual_model_routes_simple_step0_to_fast_tier() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        assert_eq!(r.mode(), TierMode::DualModel);
        let d = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "点击确定",
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Fast);
        assert!(d.use_fast_endpoint);
        assert!(!d.escalated);
        assert_eq!(d.reason, None);
    }

    #[test]
    fn dual_model_escalates_step0_complex_multi_app_prompt_to_strong() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "先读取 summary.csv 里的数据，然后填到当前网页表单里并导出 report.md",
            other_windows_count: 2,
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert!(!d.use_fast_endpoint);
        assert!(d.escalated);
        assert_eq!(d.reason, Some(EscalationReason::InitialComplexPlanning));
    }

    #[test]
    fn dual_model_deescalates_after_clean_planning_step() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d0 = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt:
                "First open the spreadsheet, then copy totals into the report document and verify.",
            other_windows_count: 2,
            ..Default::default()
        });
        assert_eq!(d0.tier, ExecutionTier::Strong);
        r.record_step_outcome(true, true);

        let d1 = r.decide_step(&StepRoutingContext {
            step_index: 1,
            prompt:
                "First open the spreadsheet, then copy totals into the report document and verify.",
            ..Default::default()
        });
        assert_eq!(d1.tier, ExecutionTier::Fast);
        assert!(d1.use_fast_endpoint);
    }

    #[test]
    fn dual_model_escalates_on_tool_error_and_deescalates_after_two_clean_steps() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d0 = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "click submit",
            ..Default::default()
        });
        assert_eq!(d0.tier, ExecutionTier::Fast);

        // Step 1: tool error escalates to Strong
        let d1 = r.decide_step(&StepRoutingContext {
            step_index: 1,
            prompt: "click submit",
            had_tool_error: true,
            ..Default::default()
        });
        assert_eq!(d1.tier, ExecutionTier::Strong);
        assert!(d1.escalated);
        assert_eq!(d1.reason, Some(EscalationReason::ToolError));
        r.record_step_outcome(true, true);

        // Step 2: only 1 clean step so far -> remains on Strong (hysteresis)
        let d2 = r.decide_step(&StepRoutingContext {
            step_index: 2,
            prompt: "click submit",
            ..Default::default()
        });
        assert_eq!(d2.tier, ExecutionTier::Strong);
        assert!(!d2.escalated);
        r.record_step_outcome(true, true);

        // Step 3: 2 consecutive clean verified steps -> de-escalates to Fast!
        let d3 = r.decide_step(&StepRoutingContext {
            step_index: 3,
            prompt: "click submit",
            ..Default::default()
        });
        assert_eq!(d3.tier, ExecutionTier::Fast);
        assert!(d3.use_fast_endpoint);
    }

    #[test]
    fn dual_model_escalates_on_zero_visual_change_retry() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 2,
            prompt: "toggle switch",
            no_change_streak: 1,
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert_eq!(d.reason, Some(EscalationReason::ZeroVisualChangeRetry));
    }

    #[test]
    fn dual_model_escalates_on_visual_precision_ambiguity_and_zoom() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 3,
            prompt: "align icon",
            zoom_or_precision_step: true,
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert_eq!(d.reason, Some(EscalationReason::VisualPrecisionAmbiguity));
    }

    #[test]
    fn dual_model_escalates_on_recovery_intervention() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 4,
            prompt: "fill dialog",
            recovery_triggered: true,
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert_eq!(d.reason, Some(EscalationReason::RecoveryIntervention));
    }

    #[test]
    fn dual_model_escalates_on_final_verify_failure() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 5,
            prompt: "save file",
            final_verify_failed: true,
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert_eq!(d.reason, Some(EscalationReason::FinalVerifyFailure));
    }

    #[test]
    fn dual_model_escalates_on_high_risk_decision() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "send message",
            high_risk_detected: true,
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Strong);
        assert_eq!(d.reason, Some(EscalationReason::HighRiskDecision));
    }

    #[test]
    fn dual_model_fast_endpoint_fallback_records_strong_escalation() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d0 = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "scroll down",
            ..Default::default()
        });
        assert_eq!(d0.tier, ExecutionTier::Fast);
        r.record_fast_endpoint_fallback();
        r.record_llm_call(ExecutionTier::Strong);
        let snap = r.telemetry();
        assert_eq!(snap.tier_escalations, 1);
        assert_eq!(snap.tier_strong_calls, 1);
        assert_eq!(snap.tier_fast_calls, 0);
        assert_eq!(r.current_tier(), ExecutionTier::Strong);
    }

    #[test]
    fn single_server_tiered_thinking_drops_budget_on_routine_steps() {
        let mut r = TieredRouter::from_config(&single_thinking_cfg());
        assert_eq!(r.mode(), TierMode::SingleServerThinking);
        let d = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "scroll down",
            ..Default::default()
        });
        assert_eq!(d.tier, ExecutionTier::Fast);
        assert!(!d.use_fast_endpoint);
        assert_eq!(d.thinking_budget_override, Some(0));
    }

    #[test]
    fn single_server_tiered_thinking_custom_low_32_and_high_512_budgets() {
        let cfg = TieredRoutingConfig {
            tiered_thinking: true,
            tiered_think_low: Some(32),
            tiered_think_high: Some(512),
            ..Default::default()
        };
        let mut r = TieredRouter::from_config(&cfg);
        let d_fast = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "press enter",
            ..Default::default()
        });
        assert_eq!(d_fast.thinking_budget_override, Some(32));

        let d_strong = r.decide_step(&StepRoutingContext {
            step_index: 1,
            prompt: "press enter",
            had_tool_error: true,
            ..Default::default()
        });
        assert_eq!(d_strong.thinking_budget_override, Some(512));
    }

    #[test]
    fn single_server_tiered_thinking_escalates_on_step0_planning_error_and_recovery() {
        let mut r = TieredRouter::from_config(&single_thinking_cfg());
        let d0 = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "First inspect the browser table, then write report.md and verify the numbers.",
            other_windows_count: 2,
            ..Default::default()
        });
        assert_eq!(d0.tier, ExecutionTier::Strong);
        assert_eq!(d0.thinking_budget_override, Some(DEFAULT_TIERED_THINK_HIGH));

        let d_rec = r.decide_step(&StepRoutingContext {
            step_index: 2,
            prompt: "continue",
            recovery_triggered: true,
            ..Default::default()
        });
        assert_eq!(d_rec.tier, ExecutionTier::Strong);
        assert_eq!(
            d_rec.thinking_budget_override,
            Some(CRITICAL_TIERED_THINK_HIGH)
        );
    }

    #[test]
    fn single_server_tiered_thinking_deescalates_after_recovery_succeeds() {
        let mut r = TieredRouter::from_config(&single_thinking_cfg());
        let d1 = r.decide_step(&StepRoutingContext {
            step_index: 1,
            prompt: "click button",
            recovery_triggered: true,
            ..Default::default()
        });
        assert_eq!(d1.tier, ExecutionTier::Strong);
        assert_eq!(
            d1.thinking_budget_override,
            Some(CRITICAL_TIERED_THINK_HIGH)
        );

        r.record_step_outcome(true, true);
        let d2 = r.decide_step(&StepRoutingContext {
            step_index: 2,
            prompt: "click button",
            ..Default::default()
        });
        assert_eq!(d2.tier, ExecutionTier::Strong);
        r.record_step_outcome(true, true);

        let d3 = r.decide_step(&StepRoutingContext {
            step_index: 3,
            prompt: "click button",
            ..Default::default()
        });
        assert_eq!(d3.tier, ExecutionTier::Fast);
        assert_eq!(d3.thinking_budget_override, Some(0));
    }

    #[test]
    fn hybrid_mode_combines_dual_endpoint_and_adaptive_thinking_budgets() {
        let cfg = TieredRoutingConfig {
            fast_model: Some("compact-4b".into()),
            fast_url: Some("http://127.0.0.1:18210".into()),
            tiered_thinking: true,
            tiered_think_low: Some(16),
            tiered_think_high: Some(320),
            ..Default::default()
        };
        let mut r = TieredRouter::from_config(&cfg);
        assert_eq!(r.mode(), TierMode::Hybrid);

        let d0 = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "click ok",
            ..Default::default()
        });
        assert!(d0.use_fast_endpoint);
        assert_eq!(d0.thinking_budget_override, Some(16));

        let d1 = r.decide_step(&StepRoutingContext {
            step_index: 1,
            prompt: "click ok",
            final_verify_failed: true,
            ..Default::default()
        });
        assert!(!d1.use_fast_endpoint);
        assert_eq!(
            d1.thinking_budget_override,
            Some(CRITICAL_TIERED_THINK_HIGH)
        );
    }

    #[test]
    fn telemetry_counters_track_fast_strong_and_escalations_accurately() {
        let mut r = TieredRouter::from_config(&dual_cfg());
        let d0 = r.decide_step(&StepRoutingContext {
            step_index: 0,
            prompt: "scroll down",
            ..Default::default()
        });
        r.record_llm_call(d0.tier);
        r.record_step_outcome(true, true);

        let d1 = r.decide_step(&StepRoutingContext {
            step_index: 1,
            prompt: "scroll down",
            had_tool_error: true,
            ..Default::default()
        });
        r.record_llm_call(d1.tier);
        r.record_step_outcome(true, true);

        let d2 = r.decide_step(&StepRoutingContext {
            step_index: 2,
            prompt: "scroll down",
            ..Default::default()
        });
        r.record_llm_call(d2.tier);
        r.record_step_outcome(true, true);

        let d3 = r.decide_step(&StepRoutingContext {
            step_index: 3,
            prompt: "scroll down",
            ..Default::default()
        });
        r.record_llm_call(d3.tier);

        let snap = r.telemetry();
        assert_eq!(snap.tier_fast_calls, 2);
        assert_eq!(snap.tier_strong_calls, 2);
        assert_eq!(snap.tier_escalations, 1);
    }

    #[test]
    fn fast_endpoint_inherits_primary_url_when_only_fast_model_set() {
        let cfg = TieredRoutingConfig {
            fast_model: Some("small-vl".into()),
            ..Default::default()
        };
        assert!(cfg.is_dual_model_enabled());
        assert_eq!(
            cfg.effective_fast_url("http://127.0.0.1:18200"),
            "http://127.0.0.1:18200"
        );
        assert_eq!(cfg.effective_fast_model("big-vl"), "small-vl");
        assert_eq!(
            cfg.effective_fast_api_key("http://127.0.0.1:18200", Some("primary-tok"))
                .as_deref(),
            Some("primary-tok")
        );

        let sep = TieredRoutingConfig {
            fast_model: Some("small-vl".into()),
            fast_url: Some("http://127.0.0.1:18210".into()),
            ..Default::default()
        };
        // Separate URL does NOT silently leak primary API key.
        assert_eq!(
            sep.effective_fast_api_key("http://127.0.0.1:18200", Some("primary-tok")),
            None
        );
    }

    #[test]
    fn apply_tiered_thinking_override_respects_off_and_server_modes() {
        let base = StepThinkingPlan {
            enable_thinking: Some(false),
            reasoning_budget_tokens: None,
            reasoning_effort: None,
            max_tokens: 1536,
            consumed_adaptive_slot: false,
            thinking_active: false,
        };
        let off = ThinkingSettings {
            mode: ThinkingMode::Off,
            ..Default::default()
        };
        assert_eq!(
            apply_tiered_thinking_override(base.clone(), &off, 1536, Some(384)),
            base
        );

        let adaptive = ThinkingSettings {
            mode: ThinkingMode::Adaptive,
            effort: Some("medium".into()),
            budget: 256,
        };
        let high = apply_tiered_thinking_override(base.clone(), &adaptive, 1536, Some(384));
        assert_eq!(high.enable_thinking, Some(true));
        assert_eq!(high.reasoning_budget_tokens, Some(384));
        assert!(high.thinking_active);
        assert_eq!(high.max_tokens, 1536);

        let low = apply_tiered_thinking_override(high, &adaptive, 1536, Some(0));
        assert_eq!(low.enable_thinking, Some(false));
        assert_eq!(low.reasoning_budget_tokens, None);
        assert!(!low.thinking_active);
    }
}
