//! Long-horizon subgoal progress tracker, progress-aware step budget allocator,
//! general-purpose self-recovery advisor, and cross-app worker artifact manifest.
//!
//! Designed for complex 20–50 step multi-application desktop workflows without any
//! application- or site-specific hardcoding:
//! - [`SubgoalTracker`] preserves the default 28-step budget for ordinary or stagnant
//!   tasks while granting bounded `+8`-step extensions (up to `DIVE_MAX_EXTENDED_STEPS`,
//!   default 48) whenever verified forward progress milestones accumulate.
//! - [`RecoveryAdvisor`] detects modal/focus-steal deadlocks, repeated zero-change
//!   click/control/shortcut stagnation, and scroll-and-hunt boundary exhaustion, injecting
//!   concise, rate-limited strategy-switch cues.
//! - [`build_worker_artifact_manifest`] scans newly created/modified workspace artifacts
//!   after synchronous or asynchronous `delegate_worker` runs so the fast-brain planner
//!   always receives verified relative paths and byte sizes.

use crate::planner::worker::BackgroundJobInfo;
use crate::types::{clamp_max_extended_steps, DEFAULT_AGENT_BASE_STEPS};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Default step grant per verified milestone batch.
pub const DEFAULT_EXTENSION_GRANT: usize = 8;
/// Distinct verified progress milestones required to earn one `+8` step extension.
pub const MILESTONES_PER_EXTENSION: usize = 2;
/// Maximum consecutive stagnant steps allowed before refusing budget extensions.
const MAX_STAGNANT_STEPS_FOR_EXTENSION: usize = 1;
/// Area ratio threshold (percent) below which an unexpected foreground switch is classified
/// as a smaller modal dialog or overlay stealing focus from the main window.
const MODAL_AREA_RATIO_PCT: i64 = 55;
/// Proximity radius (0..1000 normalized units) for clustering repeated zero-change clicks.
const ZERO_CHANGE_CLICK_RADIUS: i32 = 45;
/// Maximum directory traversal depth when scanning worker artifacts.
const ARTIFACT_SCAN_MAX_DEPTH: usize = 2;
/// Maximum files listed in a compact worker artifact manifest.
pub const DEFAULT_ARTIFACT_MANIFEST_LIMIT: usize = 16;

/// Verified forward-progress milestone kinds used to authorize bounded step extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressMilestone {
    /// Active window or app changed to a previously unseen `(window_id, title)` state.
    WindowOrAppSwitch { window_id: String, title: String },
    /// A workspace artifact was created or updated on disk.
    WorkspaceArtifactWritten { path: String },
    /// Text input, form submission, or UI commit succeeded with verified effect.
    InputOrSubmitVerified { key: String },
    /// A distinct visual or accessibility state transition was verified.
    VisualOrUiStateChange { key: String },
    /// Slow-brain worker completed a subgoal handoff cleanly.
    WorkerHandoffCompleted { id: String },
}

impl ProgressMilestone {
    fn dedup_key(&self) -> String {
        match self {
            Self::WindowOrAppSwitch { window_id, title } => {
                format!("win:{}|{}", window_id.trim(), title.trim().to_lowercase())
            }
            Self::WorkspaceArtifactWritten { path } => {
                format!("art:{}", path.trim().replace('\\', "/").to_lowercase())
            }
            Self::InputOrSubmitVerified { key } => format!("inp:{}", key.trim().to_lowercase()),
            Self::VisualOrUiStateChange { key } => format!("vis:{}", key.trim().to_lowercase()),
            Self::WorkerHandoffCompleted { id } => format!("wrk:{}", id.trim().to_lowercase()),
        }
    }
}

/// Progress-aware dynamic step budget controller for long-horizon Computer Use turns.
#[derive(Debug, Clone)]
pub struct SubgoalTracker {
    base_budget: usize,
    max_budget: usize,
    current_budget: usize,
    extension_step: usize,
    extensions_granted: usize,
    seen_milestones: HashSet<String>,
    total_milestones: usize,
    unspent_milestones: usize,
    stagnant_steps: usize,
    steps_since_last_milestone: usize,
    max_iter_entered: usize,
}

impl SubgoalTracker {
    pub fn new(max_extended_steps: usize) -> Self {
        Self::with_params(
            DEFAULT_AGENT_BASE_STEPS,
            clamp_max_extended_steps(max_extended_steps),
            DEFAULT_EXTENSION_GRANT,
        )
    }

    pub fn with_params(base_budget: usize, max_budget: usize, extension_step: usize) -> Self {
        let base = base_budget.max(1);
        let max_b = max_budget.max(base);
        Self {
            base_budget: base,
            max_budget: max_b,
            current_budget: base,
            extension_step: extension_step.max(1),
            extensions_granted: 0,
            seen_milestones: HashSet::new(),
            total_milestones: 0,
            unspent_milestones: 0,
            stagnant_steps: 0,
            steps_since_last_milestone: 0,
            max_iter_entered: 0,
        }
    }

    pub fn base_budget(&self) -> usize {
        self.base_budget
    }

    pub fn max_budget(&self) -> usize {
        self.max_budget
    }

    pub fn current_budget(&self) -> usize {
        self.current_budget
    }

    pub fn extensions_granted(&self) -> usize {
        self.extensions_granted
    }

    pub fn total_milestones(&self) -> usize {
        self.total_milestones
    }

    pub fn stagnant_steps(&self) -> usize {
        self.stagnant_steps
    }

    /// Number of iterations actually entered beyond the base 28-step budget.
    pub fn extended_steps_used(&self) -> usize {
        self.max_iter_entered.saturating_sub(self.base_budget)
    }

    /// Record outcomes for a completed step. Distinct milestones earn extension credit and
    /// clear stagnation; steps without verified forward progress increment `stagnant_steps`.
    /// Returns the count of newly recorded distinct milestones.
    pub fn record_step(
        &mut self,
        milestones: &[ProgressMilestone],
        had_verified_progress: bool,
    ) -> usize {
        let mut added = 0usize;
        for m in milestones {
            let key = m.dedup_key();
            if !key.is_empty() && self.seen_milestones.insert(key) {
                added += 1;
                self.total_milestones += 1;
                self.unspent_milestones += 1;
            }
        }
        if added > 0 || had_verified_progress {
            self.stagnant_steps = 0;
            if added > 0 {
                self.steps_since_last_milestone = 0;
            } else {
                self.steps_since_last_milestone += 1;
            }
        } else {
            self.stagnant_steps += 1;
            self.steps_since_last_milestone += 1;
        }
        added
    }

    /// Check whether iteration `iter` (0-indexed) may execute. When `iter == current_budget`,
    /// grants one bounded extension (`+extension_step`, capped at `max_budget`) if and only if
    /// verified distinct milestones were earned and the turn is not currently stagnant.
    /// Returns `(can_continue, newly_granted_steps)`.
    pub fn can_continue_or_extend(&mut self, iter: usize) -> (bool, usize) {
        let mut granted = 0usize;
        if iter >= self.current_budget {
            granted = self.try_extend_budget();
        }
        if iter < self.current_budget {
            self.max_iter_entered = self.max_iter_entered.max(iter + 1);
            (true, granted)
        } else {
            (false, 0)
        }
    }

    fn try_extend_budget(&mut self) -> usize {
        if self.current_budget >= self.max_budget {
            return 0;
        }
        if self.stagnant_steps > MAX_STAGNANT_STEPS_FOR_EXTENSION {
            return 0;
        }
        if self.steps_since_last_milestone > 4 {
            return 0;
        }
        if self.unspent_milestones < MILESTONES_PER_EXTENSION {
            return 0;
        }
        let grant = self
            .extension_step
            .min(self.max_budget.saturating_sub(self.current_budget));
        if grant == 0 {
            return 0;
        }
        self.current_budget += grant;
        self.extensions_granted += 1;
        // Require fresh distinct milestones for any subsequent extension batch.
        self.unspent_milestones = 0;
        grant
    }
}

/// Extract verified progress milestones from a single tool execution outcome.
#[allow(clippy::too_many_arguments)]
pub fn extract_step_milestones(
    tool_name: &str,
    args: Option<&Value>,
    receipt: Option<&Value>,
    is_err: bool,
    had_visual_or_ui_change: bool,
    active_win_id: &str,
    active_title: &str,
    state_digest_hash: Option<u64>,
    step_seq: usize,
) -> (Vec<ProgressMilestone>, bool) {
    if is_err {
        return (Vec::new(), false);
    }
    let mut milestones = Vec::new();
    let mut verified_progress = had_visual_or_ui_change;

    let cancelled = receipt
        .and_then(|v| v.get("cancelled_by_user"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let receipt_ok_false =
        receipt.and_then(|v| v.get("ok")).and_then(|x| x.as_bool()) == Some(false);
    if cancelled || receipt_ok_false {
        return (Vec::new(), false);
    }

    // 1. Window or app switch / title transition
    let active_win_changed = receipt
        .and_then(|v| v.get("active_window_changed"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let title_changed = receipt
        .and_then(|v| v.get("title_changed"))
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    if active_win_changed || title_changed || matches!(tool_name, "launch_app" | "window_action") {
        let wid = receipt
            .and_then(|v| {
                v.get("active_window_id")
                    .or_else(|| v.get("window_id"))
                    .and_then(|x| x.as_str())
            })
            .unwrap_or(active_win_id);
        let title = receipt
            .and_then(|v| {
                v.get("active_title")
                    .or_else(|| v.get("title"))
                    .and_then(|x| x.as_str())
            })
            .unwrap_or(active_title);
        if !wid.is_empty() || !title.is_empty() {
            milestones.push(ProgressMilestone::WindowOrAppSwitch {
                window_id: wid.to_string(),
                title: title.to_string(),
            });
            verified_progress = true;
        }
    }

    // 2. Workspace artifact written or archived (write_file, edit_file, move_file, run_command, delegate_worker)
    if matches!(tool_name, "write_file" | "edit_file" | "move_file") {
        let locked = receipt
            .and_then(|v| v.get("write_locked_by_app"))
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if !locked {
            if let Some(p) = args
                .and_then(|a| a.get("path").or_else(|| a.get("destination")))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                milestones.push(ProgressMilestone::WorkspaceArtifactWritten {
                    path: format!("{}#{}", p.trim(), step_seq / 4),
                });
                verified_progress = true;
            }
        }
    }
    if let Some(v) = receipt {
        for field in ["created_files", "cwd_created", "cwd_modified"] {
            if let Some(arr) = v.get(field).and_then(|x| x.as_array()) {
                for item in arr.iter().take(6) {
                    if let Some(p) = item.as_str().filter(|s| !s.trim().is_empty()) {
                        milestones.push(ProgressMilestone::WorkspaceArtifactWritten {
                            path: p.trim().to_string(),
                        });
                        verified_progress = true;
                    }
                }
            }
        }
        if tool_name == "delegate_worker" && v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
            let wid = v
                .get("job_id")
                .or_else(|| v.get("workdir"))
                .and_then(|x| x.as_str())
                .unwrap_or("worker");
            milestones.push(ProgressMilestone::WorkerHandoffCompleted {
                id: format!("{}#{}", wid, step_seq),
            });
            verified_progress = true;
        }
    }

    // 3. Verified text input or submit
    if matches!(tool_name, "paste_text" | "act_control" | "send_keys") {
        let effect_ok = receipt
            .and_then(|v| v.get("effect_verified"))
            .and_then(|x| x.as_bool())
            == Some(true)
            || receipt
                .and_then(|v| v.get("typed_ok"))
                .and_then(|x| x.as_bool())
                == Some(true)
            || (tool_name == "paste_text"
                && receipt
                    .and_then(|v| v.get("input_dispatched"))
                    .and_then(|x| x.as_bool())
                    == Some(true)
                && receipt
                    .and_then(|v| v.get("effect_verified"))
                    .and_then(|x| x.as_bool())
                    != Some(false));
        if effect_ok || (had_visual_or_ui_change && tool_name != "send_keys") {
            let text_tag = args
                .and_then(|a| {
                    a.get("text")
                        .or_else(|| a.get("key"))
                        .and_then(|v| v.as_str())
                })
                .unwrap_or(tool_name);
            let short: String = text_tag.chars().take(48).collect();
            milestones.push(ProgressMilestone::InputOrSubmitVerified {
                key: format!("{}:{}:{}", tool_name, active_win_id, short),
            });
            verified_progress = true;
        }
    }

    // 4. Visual / UI state change milestone
    if had_visual_or_ui_change {
        let vis_key = if let Some(h) = state_digest_hash {
            format!("{}:{:016x}", active_win_id, h)
        } else {
            let ui_delta = receipt
                .and_then(|v| v.get("ui_added").or_else(|| v.get("ui_changed")))
                .and_then(|x| x.as_array())
                .and_then(|a| a.first())
                .and_then(|s| s.as_str())
                .unwrap_or("");
            let target_hint = args
                .and_then(|a| {
                    a.get("target")
                        .or_else(|| a.get("key"))
                        .and_then(|v| v.as_str())
                })
                .unwrap_or("");
            if !ui_delta.is_empty() {
                format!("ui:{}:{}", active_win_id, ui_delta)
            } else if !target_hint.is_empty() {
                format!("act:{}:{}:{}", tool_name, active_win_id, target_hint)
            } else {
                format!("step:{}:{}:{}", tool_name, active_win_id, step_seq)
            }
        };
        milestones.push(ProgressMilestone::VisualOrUiStateChange { key: vis_key });
        verified_progress = true;
    }

    (milestones, verified_progress)
}

/// Kind of general-purpose recovery intervention emitted by [`RecoveryAdvisor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryKind {
    ModalFocusSteal,
    ZeroChangeStrategySwitch,
    ScrollBoundaryExhaustion,
    HumanHandoffNeeded,
}

/// Detect common anti-bot / CAPTCHA / human-verification interstitials in a window title or
/// accessibility text snapshot (general patterns, zero site-name hardcoding).
pub fn detect_human_verification_gate(title: &str, text_excerpt: &str) -> Option<&'static str> {
    let combined = format!(
        "{}\n{}",
        title.to_ascii_lowercase(),
        text_excerpt
            .chars()
            .take(2000)
            .collect::<String>()
            .to_ascii_lowercase()
    );
    const PATTERNS: &[(&str, &str)] = &[
        ("client challenge", "anti-bot client challenge"),
        ("verify you are human", "human verification challenge"),
        ("prove you are human", "human verification challenge"),
        ("are you a robot", "CAPTCHA verification"),
        ("captcha", "CAPTCHA verification"),
        ("cf-turnstile", "anti-bot verification challenge"),
        ("just a moment...", "browser verification gate"),
        ("checking your browser", "browser verification gate"),
        ("performing security verification", "browser verification gate"),
        ("unusual traffic from your computer", "anti-bot traffic challenge"),
        ("人机验证", "人机验证页面"),
        ("安全验证", "安全验证页面"),
        ("滑块验证", "滑块验证页面"),
        ("行为验证", "行为验证页面"),
        ("请拖动滑块完成拼图", "滑块验证页面"),
        ("two-factor authentication", "two-factor authentication prompt"),
        ("2-step verification", "two-factor authentication prompt"),
        ("enter verification code", "two-factor authentication prompt"),
        ("两步验证", "两步验证页面"),
        ("双重验证", "双重验证页面"),
        ("短信验证码登录", "短信验证码登录页面"),
        ("payment confirmation", "payment confirmation page"),
        ("3d secure", "payment verification page"),
        ("确认支付", "支付确认页面"),
    ];
    for &(needle, label) in PATTERNS {
        if combined.contains(needle) {
            return Some(label);
        }
    }
    None
}

/// Actionable recovery cue injected into the planner conversation on detected deadlock/stagnation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryIntervention {
    pub kind: RecoveryKind,
    pub cue: String,
    pub escalate_tier: bool,
}

/// Observation snapshot fed to [`RecoveryAdvisor`] after each tool step.
#[derive(Debug, Clone, Default)]
pub struct RecoveryStepObservation<'a> {
    pub tool_name: &'a str,
    pub is_err: bool,
    pub unmeasured: bool,
    pub intentional_window_switch: bool,
    /// `true` when the tool receipt already surfaced structured `dialog_controls` for a
    /// newly opened dialog (so a normal Save/Close dialog does not immediately look deadlocked
    /// unless the planner ignores it on a subsequent step).
    pub dialog_controls_surfaced: bool,
    pub had_visual_or_ui_change: bool,
    pub active_window_changed: bool,
    pub title_changed: bool,
    pub focused_changed: bool,
    pub overlay_popup_detected: bool,
    pub focus_failed: bool,
    pub requested_window_id: Option<&'a str>,
    pub active_window_id: &'a str,
    pub active_window_title: &'a str,
    /// `(width, height)` of the currently active window, if known.
    pub active_window_size: Option<(i32, i32)>,
    /// Click coordinates `(x, y)` in `0..1000` normalized space, if applicable.
    pub click_point: Option<(i32, i32)>,
    /// Control key or chord signature for non-coordinate actions (`act_control`, `send_keys`).
    pub action_key: Option<&'a str>,
    /// Scroll direction (`"down"`, `"up"`, `"left"`, `"right"`) if this was a scroll/paging step.
    pub scroll_direction: Option<&'a str>,
    /// Whether the latest screen digest was unchanged compared to the previous capture.
    pub screen_digest_unchanged: bool,
    /// Optional tool output or accessibility text excerpt for detecting human verification gates.
    pub text_excerpt: &'a str,
}

/// General-purpose, zero-hardcoding runtime self-recovery detector.
#[derive(Debug, Clone, Default)]
pub struct RecoveryAdvisor {
    main_window_id: String,
    main_window_area: i64,
    pending_modal_id: String,
    focus_fail_streak: usize,
    last_modal_notified_id: String,
    last_gate_notified_key: String,

    last_zero_tool: String,
    last_zero_click: Option<(i32, i32)>,
    last_zero_key: String,
    zero_change_streak: usize,
    zero_change_notified: bool,
    any_zero_change_streak: usize,
    any_zero_change_notified: bool,
    handoff_escalated: bool,

    last_scroll_dir: String,
    scroll_stagnant_streak: usize,
    scroll_notified: bool,

    interventions_count: usize,
}

impl RecoveryAdvisor {
    pub fn new(initial_win_id: Option<&str>, initial_win_size: Option<(i32, i32)>) -> Self {
        let mut s = Self::default();
        if let Some(id) = initial_win_id.filter(|x| !x.is_empty()) {
            s.main_window_id = id.to_string();
        }
        if let Some((w, h)) = initial_win_size {
            if w > 0 && h > 0 {
                s.main_window_area = (w as i64) * (h as i64);
            }
        }
        s
    }

    pub fn interventions_count(&self) -> usize {
        self.interventions_count
    }

    /// Inspect the latest tool execution observation and return a concise recovery
    /// intervention if a modal/focus deadlock, zero-change action stagnation, or
    /// scroll boundary exhaustion is detected.
    pub fn observe_step(
        &mut self,
        obs: &RecoveryStepObservation<'_>,
    ) -> Option<RecoveryIntervention> {
        let mut intervention: Option<RecoveryIntervention> = None;

        // --- 0. Human Verification / CAPTCHA Gate Detection ---
        if obs.tool_name != "request_human_help" {
            if let Some(gate_label) =
                detect_human_verification_gate(obs.active_window_title, obs.text_excerpt)
            {
                let gate_key = format!("{}|{}", obs.active_window_id, gate_label);
                if gate_key != self.last_gate_notified_key {
                    self.last_gate_notified_key = gate_key;
                    intervention = Some(RecoveryIntervention {
                        kind: RecoveryKind::HumanHandoffNeeded,
                        cue: format!(
                            "[RECOVERY — HUMAN HANDOFF]: Detected {} on the current screen. NEVER attempt to bypass CAPTCHA or repeat clicks on this gate — immediately call `request_human_help(reason=\"{}\", instruction=\"...\")` to pause for the user (or stop and report clearly if handoff is unavailable).",
                            gate_label, gate_label
                        ),
                        escalate_tier: true,
                    });
                }
            }
        }

        // --- 1. Modal / Focus-Steal Deadlock Detection ---
        if obs.focus_failed {
            self.focus_fail_streak += 1;
        } else if !obs.is_err && (obs.had_visual_or_ui_change || obs.tool_name == "window_action") {
            self.focus_fail_streak = 0;
        }

        let new_area = obs
            .active_window_size
            .filter(|(w, h)| *w > 0 && *h > 0)
            .map(|(w, h)| (w as i64) * (h as i64))
            .unwrap_or(0);

        let switched_to_smaller_dialog = obs.active_window_changed
            && !obs.intentional_window_switch
            && !obs.active_window_id.is_empty()
            && !self.main_window_id.is_empty()
            && obs.active_window_id != self.main_window_id
            && new_area > 0
            && self.main_window_area > 0
            && new_area.saturating_mul(100)
                <= self.main_window_area.saturating_mul(MODAL_AREA_RATIO_PCT);

        let ignored_pending_modal = !self.pending_modal_id.is_empty()
            && obs.active_window_id == self.pending_modal_id
            && obs
                .requested_window_id
                .is_some_and(|req| !req.is_empty() && req != self.pending_modal_id);

        if switched_to_smaller_dialog && obs.dialog_controls_surfaced && !obs.overlay_popup_detected
        {
            self.pending_modal_id = obs.active_window_id.to_string();
        } else if !obs.active_window_id.is_empty() && obs.active_window_id != self.pending_modal_id
        {
            self.pending_modal_id.clear();
        }

        let unexpected_silent_modal = switched_to_smaller_dialog && !obs.dialog_controls_surfaced;

        let mismatched_parent_with_overlay = obs.overlay_popup_detected
            || ignored_pending_modal
            || (obs.requested_window_id.is_some_and(|req| {
                !req.is_empty() && !obs.active_window_id.is_empty() && req != obs.active_window_id
            }) && obs.focus_failed);

        let modal_key = format!("{}|{}", obs.active_window_id, obs.active_window_title);
        if (unexpected_silent_modal
            || mismatched_parent_with_overlay
            || self.focus_fail_streak >= 2)
            && (modal_key != self.last_modal_notified_id || self.focus_fail_streak == 2)
        {
            self.last_modal_notified_id = modal_key;
            let dlg_desc = if !obs.active_window_title.trim().is_empty() {
                format!(
                    "\"{}\" (window_id={})",
                    obs.active_window_title.trim(),
                    obs.active_window_id
                )
            } else if !obs.active_window_id.is_empty() {
                format!("window_id={}", obs.active_window_id)
            } else {
                "an unexpected foreground overlay/dialog".to_string()
            };
            intervention = Some(RecoveryIntervention {
                kind: RecoveryKind::ModalFocusSteal,
                cue: format!(
                    "[RECOVERY — MODAL/FOCUS]: Foreground focus shifted to {} or focus repeatedly failed on the underlying window. Inspect the active foreground dialog (`inspect_window` / `screenshot`), confirm or dismiss it (`Escape` or click its dialog button), and only then refocus the target window cleanly.",
                    dlg_desc
                ),
                escalate_tier: true,
            });
        } else if !obs.active_window_id.is_empty()
            && !switched_to_smaller_dialog
            && !obs.overlay_popup_detected
        {
            // Update tracked main window when switching cleanly to a full-sized window.
            if self.main_window_id.is_empty()
                || obs.active_window_id != self.main_window_id
                || new_area > self.main_window_area
            {
                if new_area > 0 {
                    self.main_window_id = obs.active_window_id.to_string();
                    self.main_window_area = new_area;
                } else if self.main_window_id.is_empty() {
                    self.main_window_id = obs.active_window_id.to_string();
                }
            }
            if obs.active_window_id != self.last_modal_notified_id {
                self.last_modal_notified_id.clear();
            }
        }

        // --- 2. Scroll-and-Hunt Boundary Exhaustion ---
        if let Some(dir) = obs.scroll_direction.filter(|d| !d.is_empty()) {
            let no_scroll_effect = !obs.is_err
                && !obs.unmeasured
                && (!obs.had_visual_or_ui_change || obs.screen_digest_unchanged)
                && !obs.title_changed
                && !obs.active_window_changed;
            if no_scroll_effect {
                if self.last_scroll_dir == dir {
                    self.scroll_stagnant_streak += 1;
                } else {
                    self.last_scroll_dir = dir.to_string();
                    self.scroll_stagnant_streak = 1;
                    self.scroll_notified = false;
                }
                if self.scroll_stagnant_streak >= 2
                    && !self.scroll_notified
                    && intervention.is_none()
                {
                    self.scroll_notified = true;
                    intervention = Some(RecoveryIntervention {
                        kind: RecoveryKind::ScrollBoundaryExhaustion,
                        cue: format!(
                            "[RECOVERY — SCROLL BOUNDARY]: Repeated `{}` scrolls left the viewport unchanged (you likely hit the scroll boundary or the cursor is outside the scrollable pane). Reverse scroll direction, use in-page find (`Ctrl+F`), zoom out (`Ctrl+-`), focus inside the scrollable area, or switch tabs/views instead of scrolling further.",
                            dir
                        ),
                        escalate_tier: true,
                    });
                }
            } else {
                self.reset_scroll_state();
            }
        } else if obs.active_window_changed
            || obs.title_changed
            || matches!(
                obs.tool_name,
                "click_point" | "act_control" | "window_action" | "launch_app" | "paste_text"
            )
        {
            self.reset_scroll_state();
        }

        // --- 3. Repeated Zero-Change Click / Control / Shortcut Stagnation ---
        let is_click_or_ctrl_or_key = matches!(
            obs.tool_name,
            "click_point" | "act_control" | "send_keys" | "drag_point"
        ) && obs.scroll_direction.is_none();

        if is_click_or_ctrl_or_key {
            let any_change = obs.had_visual_or_ui_change
                || obs.active_window_changed
                || obs.title_changed
                || obs.focused_changed;
            if !obs.is_err && !obs.unmeasured && !any_change {
                let same_target = match (obs.tool_name, obs.click_point, obs.action_key) {
                    ("click_point" | "drag_point", Some((x, y)), _) => {
                        self.last_zero_tool == obs.tool_name
                            && self.last_zero_click.is_some_and(|(px, py)| {
                                (x - px).abs() <= ZERO_CHANGE_CLICK_RADIUS
                                    && (y - py).abs() <= ZERO_CHANGE_CLICK_RADIUS
                            })
                    }
                    (_, _, Some(key)) if !key.is_empty() => {
                        self.last_zero_tool == obs.tool_name && self.last_zero_key == key
                    }
                    _ => self.last_zero_tool == obs.tool_name,
                };
                if same_target {
                    self.zero_change_streak += 1;
                } else {
                    self.last_zero_tool = obs.tool_name.to_string();
                    self.last_zero_click = obs.click_point;
                    self.last_zero_key = obs.action_key.unwrap_or("").to_string();
                    self.zero_change_streak = 1;
                    self.zero_change_notified = false;
                }
                self.any_zero_change_streak += 1;
                if self.zero_change_streak >= 2
                    && !self.zero_change_notified
                    && intervention.is_none()
                {
                    self.zero_change_notified = true;
                    let action_desc = if let Some((x, y)) = obs.click_point {
                        format!("{} near ({}, {})", obs.tool_name, x, y)
                    } else if let Some(k) = obs.action_key.filter(|s| !s.is_empty()) {
                        format!("{} ({})", obs.tool_name, k)
                    } else {
                        obs.tool_name.to_string()
                    };
                    intervention = Some(RecoveryIntervention {
                        kind: RecoveryKind::ZeroChangeStrategySwitch,
                        cue: format!(
                            "[RECOVERY — STRATEGY SWITCH]: Two consecutive `{}` attempts produced zero visual or accessibility change. If an open menu, dropdown, or toolbar popup may be trapping keyboard/mouse focus, press `Escape` once (`send_keys(chords=[\"escape\"])`) to dismiss it and click inside the main document/list pane; otherwise switch interaction modality now (use `inspect_window` + `act_control`, direct `click_point` / double-click on the visible control, or keyboard `Tab`/arrows/`Enter`).",
                            action_desc
                        ),
                        escalate_tier: true,
                    });
                } else if self.any_zero_change_streak >= 3
                    && !self.any_zero_change_notified
                    && intervention.is_none()
                {
                    self.any_zero_change_notified = true;
                    intervention = Some(RecoveryIntervention {
                        kind: RecoveryKind::ZeroChangeStrategySwitch,
                        cue: "[RECOVERY — BLIND ZERO-CHANGE STREAK]: Three consecutive input actions produced zero visual or accessibility change. STOP guessing blind keyboard shortcuts or clicks — call `screenshot(full_screen=false)` or `inspect_window` now to verify what actually has focus, press `Escape` once if a stray menu or stuck Open/Save file dialog is trapping focus (to open an existing local file, close the Open dialog and call `launch_app(name=\"<exact_path>\")` or `open_file(path=\"<exact_path>\")` directly), and then act on the verified control.".to_string(),
                        escalate_tier: true,
                    });
                } else if self.zero_change_streak >= 6
                    && self.zero_change_notified
                    && !self.handoff_escalated
                    && intervention.is_none()
                {
                    self.handoff_escalated = true;
                    intervention = Some(RecoveryIntervention {
                        kind: RecoveryKind::HumanHandoffNeeded,
                        cue: "[RECOVERY — HUMAN HANDOFF]: Repeated interaction attempts still produced zero change even after switching strategy. Instead of burning remaining steps, call `request_human_help` to let the user unblock this control/dialog and then resume.".to_string(),
                        escalate_tier: true,
                    });
                }
            } else {
                self.reset_zero_change_state();
            }
        } else if obs.had_visual_or_ui_change
            || obs.active_window_changed
            || obs.title_changed
            || matches!(obs.tool_name, "screenshot" | "inspect_window" | "inspect_dom")
        {
            self.reset_zero_change_state();
        }

        if intervention.is_some() {
            self.interventions_count += 1;
        }
        intervention
    }

    fn reset_scroll_state(&mut self) {
        self.last_scroll_dir.clear();
        self.scroll_stagnant_streak = 0;
        self.scroll_notified = false;
    }

    fn reset_zero_change_state(&mut self) {
        self.last_zero_tool.clear();
        self.last_zero_click = None;
        self.last_zero_key.clear();
        self.zero_change_streak = 0;
        self.zero_change_notified = false;
        self.any_zero_change_streak = 0;
        self.any_zero_change_notified = false;
        self.handoff_escalated = false;
    }
}

/// Deterministic FNV-1a 64-bit hash over a compact grayscale screen digest buffer.
pub fn digest_bytes_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Infer scroll direction from a `scroll` or paging `send_keys` tool invocation.
pub fn extract_scroll_direction(tool_name: &str, args: Option<&Value>) -> Option<&'static str> {
    let a = args?;
    if tool_name == "scroll" {
        if let Some(d) = a.get("direction").and_then(|v| v.as_str()) {
            return match d.trim().to_ascii_lowercase().as_str() {
                "up" => Some("up"),
                "down" => Some("down"),
                "left" => Some("left"),
                "right" => Some("right"),
                _ => None,
            };
        }
        if let Some(lines) = a
            .get("delta_lines")
            .or_else(|| a.get("lines"))
            .or_else(|| a.get("amount"))
            .and_then(|v| v.as_i64())
        {
            return if lines > 0 {
                Some("up")
            } else if lines < 0 {
                Some("down")
            } else {
                None
            };
        }
        return Some("down");
    }
    if tool_name == "send_keys" {
        let chords = a.get("chords").and_then(|v| v.as_array())?;
        if chords.len() == 1 {
            let key = chords[0]
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let has_mods = chords[0]
                .get("mods")
                .and_then(|v| v.as_array())
                .is_some_and(|m| !m.is_empty());
            if !has_mods {
                return match key.as_str() {
                    "pagedown" | "page_down" | "pgdn" => Some("down"),
                    "pageup" | "page_up" | "pgup" => Some("up"),
                    _ => None,
                };
            }
        }
    }
    None
}

/// Extract a compact action key signature for `act_control` or `send_keys` zero-change tracking.
pub fn extract_action_key(tool_name: &str, args: Option<&Value>) -> Option<String> {
    let a = args?;
    match tool_name {
        "act_control" => {
            let key = a.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
            let act = a
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if key.is_empty() {
                None
            } else {
                Some(format!("{}:{}", act, key))
            }
        }
        "send_keys" => {
            if let Some(chords) = a.get("chords").and_then(|v| v.as_array()) {
                let parts: Vec<String> = chords
                    .iter()
                    .filter_map(|c| {
                        let k = c.get("key")?.as_str()?.trim().to_ascii_lowercase();
                        let mut mods: Vec<String> = c
                            .get("mods")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|m| m.as_str().map(|s| s.to_ascii_lowercase()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        mods.sort();
                        if mods.is_empty() {
                            Some(k)
                        } else {
                            Some(format!("{}+{}", mods.join("+"), k))
                        }
                    })
                    .collect();
                if !parts.is_empty() {
                    return Some(parts.join(","));
                }
            }
            a.get("text")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().chars().take(32).collect::<String>())
                .filter(|s| !s.is_empty())
        }
        _ => None,
    }
}

/// Build a compact workspace artifact manifest (`relative_path` + exact byte size) after a
/// synchronous `delegate_worker` call finishes so the fast-brain never hallucinates filenames.
pub fn build_worker_artifact_manifest(
    workdir: &Path,
    reported_created: &[String],
    since: SystemTime,
    max_entries: usize,
) -> Option<String> {
    let limit = max_entries.max(1);
    let mut entries: BTreeMap<String, u64> = BTreeMap::new();
    let cutoff = since.checked_sub(Duration::from_secs(2)).unwrap_or(since);

    // 1. Always inspect paths explicitly reported by the worker receipt.
    for raw in reported_created {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = PathBuf::from(trimmed);
        let full = if candidate.is_absolute() {
            candidate
        } else {
            workdir.join(&candidate)
        };
        if let Ok(meta) = std::fs::metadata(&full) {
            if meta.is_file() {
                let rel = normalize_relative_label(workdir, &full);
                entries.insert(rel, meta.len());
            }
        }
    }

    // 2. Scan workspace up to depth 2 for newly created/modified non-hidden files.
    if workdir.is_dir() {
        scan_recent_files(workdir, workdir, 0, cutoff, &mut entries);
    }

    if entries.is_empty() {
        return None;
    }

    let total = entries.len();
    let mut lines = Vec::with_capacity(limit.min(total) + 2);
    lines.push(format!(
        "[WORKER ARTIFACTS — verified files in \"{}\" ({} file(s)); use these EXACT relative paths when opening, reading, or attaching outputs]:",
        workdir.display(),
        total
    ));
    for (rel, bytes) in entries.iter().take(limit) {
        lines.push(format!("- {} ({} B)", rel, bytes));
    }
    if total > limit {
        lines.push(format!("- ... and {} more file(s)", total - limit));
    }
    Some(lines.join("\n"))
}

/// Build a compact artifact manifest for recently completed asynchronous worker jobs so the
/// fast-brain receives verified relative paths + byte sizes on the next turn.
pub fn build_async_worker_jobs_manifest(
    jobs: &[BackgroundJobInfo],
    max_entries: usize,
) -> Option<String> {
    let limit = max_entries.max(1);
    let mut blocks = Vec::new();
    for job in jobs.iter().rev() {
        if !matches!(job.status.as_str(), "done" | "completed" | "ok") {
            continue;
        }
        if job.created_files.is_empty() {
            continue;
        }
        let workdir = Path::new(&job.workdir);
        let mut items = Vec::new();
        for raw in job.created_files.iter().take(limit) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let cand = PathBuf::from(trimmed);
            let full = if cand.is_absolute() {
                cand
            } else {
                workdir.join(&cand)
            };
            if let Ok(meta) = std::fs::metadata(&full) {
                if meta.is_file() {
                    let rel = normalize_relative_label(workdir, &full);
                    items.push(format!("- {} ({} B)", rel, meta.len()));
                }
            } else {
                items.push(format!("- {} (size unknown)", trimmed.replace('\\', "/")));
            }
        }
        if !items.is_empty() {
            blocks.push(format!(
                "[WORKER ARTIFACTS ({}) — verified files in \"{}\"]:\n{}",
                job.job_id,
                job.workdir,
                items.join("\n")
            ));
        }
        if blocks.len() >= 2 {
            break;
        }
    }
    if blocks.is_empty() {
        None
    } else {
        Some(blocks.join("\n"))
    }
}

fn scan_recent_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    cutoff: SystemTime,
    out: &mut BTreeMap<String, u64>,
) {
    if depth > ARTIFACT_SCAN_MAX_DEPTH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "node_modules" | "target" | "__pycache__" | ".git" | "venv" | ".venv"
            )
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if depth < ARTIFACT_SCAN_MAX_DEPTH {
                scan_recent_files(root, &path, depth + 1, cutoff, out);
            }
        } else if meta.is_file() {
            let modified_recently = meta.modified().map(|mt| mt >= cutoff).unwrap_or(false);
            if modified_recently {
                let rel = normalize_relative_label(root, &path);
                out.insert(rel, meta.len());
            }
        }
    }
}

fn normalize_relative_label(root: &Path, file: &Path) -> String {
    if let Ok(rel) = file.strip_prefix(root) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if let (Ok(c_root), Ok(c_file)) = (std::fs::canonicalize(root), std::fs::canonicalize(file)) {
        if let Ok(rel) = c_file.strip_prefix(&c_root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    file.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn base_budget_stops_at_28_without_milestones() {
        let mut tr = SubgoalTracker::new(48);
        for i in 0..28 {
            let (cont, granted) = tr.can_continue_or_extend(i);
            assert!(cont);
            assert_eq!(granted, 0);
            tr.record_step(&[], false);
        }
        let (cont, granted) = tr.can_continue_or_extend(28);
        assert!(!cont);
        assert_eq!(granted, 0);
        assert_eq!(tr.current_budget(), 28);
        assert_eq!(tr.extended_steps_used(), 0);
    }

    #[test]
    fn progressing_task_extends_by_8_and_completes_32_steps() {
        let mut tr = SubgoalTracker::new(48);
        for i in 0..32 {
            let (cont, granted) = tr.can_continue_or_extend(i);
            assert!(cont, "step {} should continue", i);
            if i == 28 {
                assert_eq!(granted, 8);
                assert_eq!(tr.current_budget(), 36);
            } else {
                assert_eq!(granted, 0);
            }
            tr.record_step(
                &[ProgressMilestone::VisualOrUiStateChange {
                    key: format!("state-{}", i),
                }],
                true,
            );
        }
        assert_eq!(tr.extensions_granted(), 1);
        assert_eq!(tr.extended_steps_used(), 4);
    }

    #[test]
    fn multiple_extensions_cap_cleanly_at_max_extended_steps() {
        let mut tr = SubgoalTracker::new(48);
        for i in 0..48 {
            let (cont, _) = tr.can_continue_or_extend(i);
            assert!(cont, "step {} should execute within cap 48", i);
            tr.record_step(
                &[ProgressMilestone::InputOrSubmitVerified {
                    key: format!("field-{}", i),
                }],
                true,
            );
        }
        let (cont, granted) = tr.can_continue_or_extend(48);
        assert!(!cont);
        assert_eq!(granted, 0);
        assert_eq!(tr.current_budget(), 48);
        assert_eq!(tr.extended_steps_used(), 20);
        // 28 -> 36 -> 44 -> 48 = 3 extensions
        assert_eq!(tr.extensions_granted(), 3);
    }

    #[test]
    fn custom_max_extended_steps_clamped_and_honored() {
        let tr_low = SubgoalTracker::new(10);
        assert_eq!(tr_low.max_budget(), DEFAULT_AGENT_BASE_STEPS);

        let tr_high = SubgoalTracker::new(999);
        assert_eq!(
            tr_high.max_budget(),
            crate::types::MAX_ALLOWED_EXTENDED_STEPS
        );

        let mut tr_mid = SubgoalTracker::new(34);
        assert_eq!(tr_mid.max_budget(), 34);
        for i in 0..28 {
            assert!(tr_mid.can_continue_or_extend(i).0);
            tr_mid.record_step(
                &[ProgressMilestone::WorkspaceArtifactWritten {
                    path: format!("out_{}.txt", i),
                }],
                true,
            );
        }
        let (cont, granted) = tr_mid.can_continue_or_extend(28);
        assert!(cont);
        assert_eq!(granted, 6);
        assert_eq!(tr_mid.current_budget(), 34);
    }

    #[test]
    fn stagnant_task_refuses_step_extension() {
        let mut tr = SubgoalTracker::new(48);
        // Earn 4 milestones early, then stagnate for the last 3 steps before budget boundary.
        for i in 0..4 {
            assert!(tr.can_continue_or_extend(i).0);
            tr.record_step(
                &[ProgressMilestone::WindowOrAppSwitch {
                    window_id: format!("w{}", i),
                    title: format!("App {}", i),
                }],
                true,
            );
        }
        for i in 4..28 {
            assert!(tr.can_continue_or_extend(i).0);
            tr.record_step(&[], false);
        }
        let (cont, granted) = tr.can_continue_or_extend(28);
        assert!(!cont);
        assert_eq!(granted, 0);
        assert_eq!(tr.extended_steps_used(), 0);
    }

    #[test]
    fn oscillating_duplicate_milestones_do_not_grant_extension() {
        let mut tr = SubgoalTracker::new(48);
        for i in 0..28 {
            assert!(tr.can_continue_or_extend(i).0);
            let m = ProgressMilestone::WindowOrAppSwitch {
                window_id: "w1".into(),
                title: "Same Tab".into(),
            };
            tr.record_step(&[m], i == 0);
        }
        // Only 1 distinct milestone ever recorded (< MILESTONES_PER_EXTENSION=2) and stagnant.
        assert_eq!(tr.total_milestones(), 1);
        assert!(!tr.can_continue_or_extend(28).0);
    }

    #[test]
    fn window_switch_artifact_input_and_visual_all_count_as_distinct_milestones() {
        let (m1, ok1) = extract_step_milestones(
            "window_action",
            Some(&json!({"window_id": "w2", "action": "focus"})),
            Some(
                &json!({"ok": true, "active_window_changed": true, "active_window_id": "w2", "active_title": "Sheet"}),
            ),
            false,
            true,
            "w2",
            "Sheet",
            None,
            1,
        );
        assert!(ok1 && !m1.is_empty());

        let (m2, ok2) = extract_step_milestones(
            "write_file",
            Some(&json!({"path": "summary.md"})),
            Some(&json!({"ok": true})),
            false,
            false,
            "w2",
            "Sheet",
            None,
            2,
        );
        assert!(
            ok2 && m2
                .iter()
                .any(|m| matches!(m, ProgressMilestone::WorkspaceArtifactWritten { .. }))
        );

        let (m3, ok3) = extract_step_milestones(
            "paste_text",
            Some(&json!({"text": "Q4 revenue"})),
            Some(&json!({"ok": true, "input_dispatched": true, "effect_verified": true})),
            false,
            true,
            "w2",
            "Sheet",
            Some(0xdead_beef),
            3,
        );
        assert!(
            ok3 && m3
                .iter()
                .any(|m| matches!(m, ProgressMilestone::InputOrSubmitVerified { .. }))
        );
        assert!(m3
            .iter()
            .any(|m| matches!(m, ProgressMilestone::VisualOrUiStateChange { .. })));
    }

    #[test]
    fn stagnation_resets_when_fresh_milestone_arrives() {
        let mut tr = SubgoalTracker::new(48);
        tr.record_step(&[], false);
        tr.record_step(&[], false);
        assert_eq!(tr.stagnant_steps(), 2);
        tr.record_step(
            &[ProgressMilestone::WorkerHandoffCompleted { id: "job-1".into() }],
            true,
        );
        assert_eq!(tr.stagnant_steps(), 0);
    }

    #[test]
    fn extended_steps_used_zero_within_base_budget() {
        let mut tr = SubgoalTracker::new(48);
        for i in 0..10 {
            assert!(tr.can_continue_or_extend(i).0);
        }
        assert_eq!(tr.extended_steps_used(), 0);
    }

    #[test]
    fn modal_focus_steal_smaller_dialog_triggers_recovery_cue() {
        let mut adv = RecoveryAdvisor::new(Some("w-main"), Some((1280, 800)));
        let res = adv.observe_step(&RecoveryStepObservation {
            tool_name: "click_point",
            active_window_changed: true,
            active_window_id: "w-dlg",
            active_window_title: "Confirm Save",
            active_window_size: Some((420, 220)),
            ..Default::default()
        });
        let hit = res.expect("expected modal focus-steal intervention");
        assert_eq!(hit.kind, RecoveryKind::ModalFocusSteal);
        assert!(hit.escalate_tier);
        assert!(hit.cue.contains("Confirm Save"));
        assert!(hit.cue.contains("Escape"));
    }

    #[test]
    fn modal_focus_steal_does_not_fire_on_normal_same_size_window_switch() {
        let mut adv = RecoveryAdvisor::new(Some("w-main"), Some((1280, 800)));
        let res = adv.observe_step(&RecoveryStepObservation {
            tool_name: "window_action",
            had_visual_or_ui_change: true,
            active_window_changed: true,
            active_window_id: "w-other",
            active_window_title: "Document Editor",
            active_window_size: Some((1200, 760)),
            ..Default::default()
        });
        assert!(res.is_none());
    }

    #[test]
    fn modal_focus_steal_repeated_focus_failure_triggers_recovery_cue() {
        let mut adv = RecoveryAdvisor::new(Some("w-main"), Some((1280, 800)));
        let r1 = adv.observe_step(&RecoveryStepObservation {
            tool_name: "window_action",
            focus_failed: true,
            active_window_id: "w-blocking",
            active_window_title: "Dialog",
            ..Default::default()
        });
        assert!(r1.is_none());
        let r2 = adv.observe_step(&RecoveryStepObservation {
            tool_name: "window_action",
            focus_failed: true,
            active_window_id: "w-blocking",
            active_window_title: "Dialog",
            ..Default::default()
        });
        assert_eq!(r2.unwrap().kind, RecoveryKind::ModalFocusSteal);
    }

    #[test]
    fn modal_focus_steal_cooldown_prevents_duplicate_spam_for_same_dialog() {
        let mut adv = RecoveryAdvisor::new(Some("w-main"), Some((1280, 800)));
        let first = adv.observe_step(&RecoveryStepObservation {
            tool_name: "click_point",
            active_window_changed: true,
            active_window_id: "w-dlg",
            active_window_title: "Alert",
            active_window_size: Some((300, 180)),
            ..Default::default()
        });
        assert!(first.is_some());
        let second = adv.observe_step(&RecoveryStepObservation {
            tool_name: "inspect_window",
            active_window_changed: true,
            active_window_id: "w-dlg",
            active_window_title: "Alert",
            active_window_size: Some((300, 180)),
            ..Default::default()
        });
        assert!(second.is_none());
    }

    #[test]
    fn zero_change_click_stagnation_triggers_strategy_switch_after_two_attempts() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "click_point",
                click_point: Some((300, 400)),
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
        let hit = adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "click_point",
                click_point: Some((315, 410)),
                active_window_id: "w1",
                ..Default::default()
            })
            .expect("second nearby zero-change click must trigger strategy switch");
        assert_eq!(hit.kind, RecoveryKind::ZeroChangeStrategySwitch);
        assert!(hit.escalate_tier);
        assert!(hit.cue.contains("double-click"));
    }

    #[test]
    fn zero_change_click_distant_regions_do_not_false_trigger() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "click_point",
                click_point: Some((100, 100)),
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "click_point",
                click_point: Some((700, 700)),
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
    }

    #[test]
    fn zero_change_control_or_shortcut_stagnation_triggers_strategy_switch() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "send_keys",
                action_key: Some("ctrl+s"),
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
        let hit = adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "send_keys",
                action_key: Some("ctrl+s"),
                active_window_id: "w1",
                ..Default::default()
            })
            .expect("repeated zero-change shortcut must trigger strategy switch");
        assert_eq!(hit.kind, RecoveryKind::ZeroChangeStrategySwitch);
        assert!(hit.cue.contains("ctrl+s"));
        assert!(hit.cue.contains("Escape"));

        // A 3rd consecutive zero-change escalates via blind zero-change streak check if not yet notified;
        // verify distinct blind keys trigger the blind streak cue cleanly.
        let mut adv_blind = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        for key in ["ctrl+g", "right"] {
            assert!(adv_blind
                .observe_step(&RecoveryStepObservation {
                    tool_name: "send_keys",
                    action_key: Some(key),
                    active_window_id: "w1",
                    ..Default::default()
                })
                .is_none());
        }
        let blind_hit = adv_blind
            .observe_step(&RecoveryStepObservation {
                tool_name: "send_keys",
                action_key: Some("down"),
                active_window_id: "w1",
                ..Default::default()
            })
            .expect("3 distinct zero-change inputs must trigger blind zero-change recovery");
        assert_eq!(blind_hit.kind, RecoveryKind::ZeroChangeStrategySwitch);
        assert!(blind_hit.cue.contains("screenshot"));
        // Calling screenshot resets the blind streak cleanly.
        assert!(adv_blind
            .observe_step(&RecoveryStepObservation {
                tool_name: "screenshot",
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());

        // On the same key, 3rd consecutive zero-change fires the blind streak cue once,
        // 4th-5th remain silent while the model switches strategy, and the 6th escalates to HumanHandoffNeeded.
        let blind3 = adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "send_keys",
                action_key: Some("ctrl+s"),
                active_window_id: "w1",
                ..Default::default()
            })
            .expect("3rd zero-change must fire blind zero-change recovery before handoff");
        assert_eq!(blind3.kind, RecoveryKind::ZeroChangeStrategySwitch);

        for _ in 0..2 {
            assert!(adv
                .observe_step(&RecoveryStepObservation {
                    tool_name: "send_keys",
                    action_key: Some("ctrl+s"),
                    active_window_id: "w1",
                    ..Default::default()
                })
                .is_none());
        }

        // A 6th consecutive zero-change escalates to HumanHandoffNeeded once.
        let handoff = adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "send_keys",
                action_key: Some("ctrl+s"),
                active_window_id: "w1",
                ..Default::default()
            })
            .expect("6th zero-change must escalate to human handoff");
        assert_eq!(handoff.kind, RecoveryKind::HumanHandoffNeeded);
        assert!(handoff.cue.contains("request_human_help"));

        // Bot-check / CAPTCHA interstitial immediately triggers HumanHandoffNeeded.
        let mut adv2 = RecoveryAdvisor::new(Some("w2"), Some((1280, 800)));
        let gate_hit = adv2
            .observe_step(&RecoveryStepObservation {
                tool_name: "inspect_window",
                active_window_id: "w2",
                active_window_title: "Client Challenge - Google Chrome",
                text_excerpt: "Please verify you are human to continue",
                ..Default::default()
            })
            .expect("anti-bot interstitial must trigger immediate human handoff");
        assert_eq!(gate_hit.kind, RecoveryKind::HumanHandoffNeeded);
        assert!(gate_hit.cue.contains("request_human_help"));

        // 2FA and payment confirmation gates also trigger human handoff without false positives
        assert_eq!(
            detect_human_verification_gate("Sign in", "Enter verification code to continue"),
            Some("two-factor authentication prompt")
        );
        assert_eq!(
            detect_human_verification_gate("确认支付 - 订单", ""),
            Some("支付确认页面")
        );
        assert!(
            detect_human_verification_gate(
                "Q4_Budget.ods - LibreOffice Calc",
                "Sheet1 Revenue Expenses Total"
            )
            .is_none()
        );
    }

    #[test]
    fn zero_change_resets_after_verified_visual_change() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        adv.observe_step(&RecoveryStepObservation {
            tool_name: "act_control",
            action_key: Some("invoke:0/1"),
            active_window_id: "w1",
            ..Default::default()
        });
        adv.observe_step(&RecoveryStepObservation {
            tool_name: "act_control",
            action_key: Some("invoke:0/1"),
            had_visual_or_ui_change: true,
            active_window_id: "w1",
            ..Default::default()
        });
        // A single zero-change afterward should not immediately trigger.
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "act_control",
                action_key: Some("invoke:0/1"),
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
    }

    #[test]
    fn scroll_exhaustion_triggers_boundary_cue_on_unchanged_digest() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "scroll",
                scroll_direction: Some("down"),
                screen_digest_unchanged: true,
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
        let hit = adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "scroll",
                scroll_direction: Some("down"),
                screen_digest_unchanged: true,
                active_window_id: "w1",
                ..Default::default()
            })
            .expect("repeated unchanged scroll must trigger boundary exhaustion");
        assert_eq!(hit.kind, RecoveryKind::ScrollBoundaryExhaustion);
        assert!(hit.cue.contains("Ctrl+F"));
    }

    #[test]
    fn scroll_direction_reversal_resets_exhaustion_counter() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        adv.observe_step(&RecoveryStepObservation {
            tool_name: "scroll",
            scroll_direction: Some("down"),
            screen_digest_unchanged: true,
            active_window_id: "w1",
            ..Default::default()
        });
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "scroll",
                scroll_direction: Some("up"),
                screen_digest_unchanged: true,
                active_window_id: "w1",
                ..Default::default()
            })
            .is_none());
    }

    #[test]
    fn scroll_with_visual_progress_never_triggers_exhaustion() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        for _ in 0..5 {
            assert!(adv
                .observe_step(&RecoveryStepObservation {
                    tool_name: "scroll",
                    scroll_direction: Some("down"),
                    had_visual_or_ui_change: true,
                    screen_digest_unchanged: false,
                    active_window_id: "w1",
                    ..Default::default()
                })
                .is_none());
        }
    }

    #[test]
    fn worker_artifact_manifest_lists_relative_paths_and_byte_sizes() {
        let dir = std::env::temp_dir().join(format!("kv-subgoal-art-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("out")).unwrap();
        let before = SystemTime::now();
        std::fs::write(dir.join("report.md"), "hello world").unwrap();
        std::fs::write(dir.join("out/data.csv"), "a,b\n1,2\n").unwrap();

        let manifest = build_worker_artifact_manifest(
            &dir,
            &["report.md".into()],
            before,
            DEFAULT_ARTIFACT_MANIFEST_LIMIT,
        )
        .expect("manifest should be present");
        assert!(manifest.contains("[WORKER ARTIFACTS"));
        assert!(manifest.contains("report.md (11 B)"));
        assert!(manifest.contains("out/data.csv (8 B)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_artifact_manifest_skips_hidden_dirs_and_stale_files() {
        let dir = std::env::temp_dir().join(format!("kv-subgoal-skip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join(".hidden/secret.txt"), "x").unwrap();
        std::fs::write(dir.join("node_modules/pkg.js"), "y").unwrap();

        let future = SystemTime::now() + Duration::from_secs(60);
        let manifest = build_worker_artifact_manifest(&dir, &[], future, 16);
        assert!(manifest.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_artifact_manifest_deduplicates_reported_and_discovered_files() {
        let dir = std::env::temp_dir().join(format!("kv-subgoal-dedup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let before = SystemTime::now();
        let fp = dir.join("notes.txt");
        std::fs::write(&fp, "12345").unwrap();

        let manifest = build_worker_artifact_manifest(
            &dir,
            &[fp.to_string_lossy().into_owned(), "notes.txt".into()],
            before,
            16,
        )
        .expect("manifest");
        assert_eq!(manifest.matches("notes.txt (5 B)").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_worker_job_manifest_surfaces_completed_files_with_sizes() {
        let dir = std::env::temp_dir().join(format!("kv-subgoal-async-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("final.json"), r#"{"ok":true}"#).unwrap();

        let jobs = vec![BackgroundJobInfo {
            job_id: "bg-1".into(),
            task_preview: "generate summary".into(),
            workdir: dir.to_string_lossy().into_owned(),
            status: "done".into(),
            elapsed_ms: 1200,
            created_files: vec!["final.json".into()],
            opened_file: None,
            summary: "ok".into(),
            live_stage: "done".into(),
            recent_steps: vec![],
            session_id: None,
            resumed_session: false,
        }];
        let manifest = build_async_worker_jobs_manifest(&jobs, 16).expect("async manifest");
        assert!(manifest.contains("bg-1"));
        assert!(manifest.contains("final.json (11 B)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_intervention_counter_increments_accurately() {
        let mut adv = RecoveryAdvisor::new(Some("w1"), Some((1280, 800)));
        assert_eq!(adv.interventions_count(), 0);
        // Trigger scroll boundary exhaustion
        adv.observe_step(&RecoveryStepObservation {
            tool_name: "scroll",
            scroll_direction: Some("down"),
            screen_digest_unchanged: true,
            active_window_id: "w1",
            ..Default::default()
        });
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "scroll",
                scroll_direction: Some("down"),
                screen_digest_unchanged: true,
                active_window_id: "w1",
                ..Default::default()
            })
            .is_some());
        assert_eq!(adv.interventions_count(), 1);

        // Trigger zero-change strategy switch
        adv.observe_step(&RecoveryStepObservation {
            tool_name: "click_point",
            click_point: Some((200, 200)),
            active_window_id: "w1",
            ..Default::default()
        });
        assert!(adv
            .observe_step(&RecoveryStepObservation {
                tool_name: "click_point",
                click_point: Some((205, 205)),
                active_window_id: "w1",
                ..Default::default()
            })
            .is_some());
        assert_eq!(adv.interventions_count(), 2);
    }

    #[test]
    fn scroll_and_action_key_extractors_parse_standard_arguments() {
        assert_eq!(
            extract_scroll_direction("scroll", Some(&json!({"direction": "down"}))),
            Some("down")
        );
        assert_eq!(
            extract_scroll_direction("scroll", Some(&json!({"delta_lines": 5}))),
            Some("up")
        );
        assert_eq!(
            extract_scroll_direction("send_keys", Some(&json!({"chords": [{"key": "PageDown"}]}))),
            Some("down")
        );
        assert_eq!(
            extract_action_key(
                "act_control",
                Some(&json!({"key": "0/1/2", "action": "invoke"}))
            )
            .as_deref(),
            Some("invoke:0/1/2")
        );
        assert_eq!(
            extract_action_key(
                "send_keys",
                Some(&json!({"chords": [{"key": "S", "mods": ["Shift", "Ctrl"]}]}))
            )
            .as_deref(),
            Some("ctrl+shift+s")
        );
    }
}
