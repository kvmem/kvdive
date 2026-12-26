//! Pure platform-independent HUD state, drawer view projection, and clipboard formatting
//! extracted from `hud_win.rs` so Windows HUD rendering stays decoupled from state logic.

use kv_core::types::{ActivityKind, ConfirmDecision, HaloTarget, WorkerHudStatus};
use std::collections::VecDeque;
use std::time::Instant;
use tokio::sync::oneshot;

#[derive(Clone)]
pub(crate) struct StepRow {
    pub(crate) kind: ActivityKind,
    pub(crate) elapsed_ms: u64,
    pub(crate) summary: String,
    pub(crate) detail: String,
    pub(crate) done: bool,
}

#[derive(Clone)]
pub(crate) struct HistoryEntry {
    pub(crate) state: String,
    pub(crate) label: String,
    pub(crate) prompt: String,
    pub(crate) reply: String,
    pub(crate) elapsed_ms: Option<u64>,
    pub(crate) steps: Vec<StepRow>,
}

#[derive(Clone)]
pub(crate) struct HudVisualState {
    pub(crate) state: String,
    pub(crate) label: String,
    pub(crate) detail: String,
    pub(crate) prompt: String,
    pub(crate) reply: String,
    pub(crate) turn_started: Option<Instant>,
    pub(crate) final_elapsed_ms: Option<u64>,
    pub(crate) finished_at: Option<Instant>,
    pub(crate) steps: VecDeque<StepRow>,
    pub(crate) history: VecDeque<HistoryEntry>,
    pub(crate) worker: Option<WorkerHudStatus>,
    pub(crate) user_hidden: bool,
    pub(crate) headless: bool,
    pub(crate) drawer_pinned: bool,
    pub(crate) selected_history: Option<usize>,
    pub(crate) scroll_y: i32,
    pub(crate) max_scroll_y: i32,
    pub(crate) copy_flash_until: Option<Instant>,
    pub(crate) border_alpha: f32,
}

impl Default for HudVisualState {
    fn default() -> Self {
        Self {
            state: "ready".into(),
            label: "KV-Dive 就绪".into(),
            detail: "等待语音指令…".into(),
            prompt: String::new(),
            reply: String::new(),
            turn_started: None,
            final_elapsed_ms: None,
            finished_at: None,
            steps: VecDeque::new(),
            history: VecDeque::new(),
            worker: None,
            user_hidden: false,
            headless: false,
            drawer_pinned: false,
            selected_history: None,
            scroll_y: 0,
            max_scroll_y: 0,
            copy_flash_until: None,
            border_alpha: 0.0,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HudActionRects {
    pub(crate) card: [i32; 4],
    pub(crate) card_valid: bool,
    pub(crate) toggle_drawer: [i32; 4],
    pub(crate) toggle_drawer_valid: bool,
    pub(crate) copy_btn: [i32; 4],
    pub(crate) copy_btn_valid: bool,
    pub(crate) workspace_btn: [i32; 4],
    pub(crate) workspace_btn_valid: bool,
    pub(crate) hist_prev: [i32; 4],
    pub(crate) hist_prev_valid: bool,
    pub(crate) hist_next: [i32; 4],
    pub(crate) hist_next_valid: bool,
    pub(crate) worker_cancel: [i32; 4],
    pub(crate) worker_cancel_valid: bool,
}

#[derive(Clone)]
pub(crate) struct HaloAnimState {
    pub(crate) target: HaloTarget,
    pub(crate) started_at: Instant,
}

#[derive(Clone)]
pub(crate) struct ConfirmOverlayView {
    pub(crate) action_label: String,
    pub(crate) detail: String,
    pub(crate) deadline: Instant,
}

pub(crate) struct PendingConfirm {
    pub(crate) view: ConfirmOverlayView,
    pub(crate) reply: Option<oneshot::Sender<ConfirmDecision>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ConfirmButtonRects {
    pub(crate) confirm: [i32; 4],
    pub(crate) cancel: [i32; 4],
    pub(crate) stop: [i32; 4],
    pub(crate) win_origin: [i32; 2],
    pub(crate) valid: bool,
}

pub(crate) struct DrawerView<'a> {
    pub(crate) state: &'a str,
    pub(crate) label: &'a str,
    pub(crate) prompt: &'a str,
    pub(crate) reply: &'a str,
    pub(crate) elapsed_ms: Option<u64>,
    pub(crate) steps: Vec<&'a StepRow>,
    pub(crate) is_live_active: bool,
    pub(crate) hist_idx: Option<usize>,
    pub(crate) hist_total: usize,
}

pub(crate) fn is_active_work_state(state: &str) -> bool {
    matches!(state, "thinking" | "acting")
}

pub(crate) fn is_animated_state(state: &str) -> bool {
    matches!(
        state,
        "listening" | "preview" | "transcribing" | "thinking" | "acting"
    )
}

pub(crate) fn point_in_rect(x: i32, y: i32, r: [i32; 4]) -> bool {
    x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
}

pub(crate) fn resolve_drawer_view<'a>(st: &'a HudVisualState) -> DrawerView<'a> {
    let hist_total = st.history.len();
    if let Some(idx) = st.selected_history {
        if let Some(entry) = st.history.get(idx) {
            return DrawerView {
                state: &entry.state,
                label: &entry.label,
                prompt: &entry.prompt,
                reply: &entry.reply,
                elapsed_ms: entry.elapsed_ms,
                steps: entry.steps.iter().collect(),
                is_live_active: false,
                hist_idx: Some(idx),
                hist_total,
            };
        }
    }
    let live_has_content = !st.prompt.is_empty() || !st.reply.is_empty() || !st.steps.is_empty();
    let live_active = is_active_work_state(&st.state)
        || matches!(st.state.as_str(), "listening" | "preview" | "transcribing");
    if live_active || live_has_content {
        let elapsed_ms = if live_active {
            st.turn_started.map(|t| t.elapsed().as_millis() as u64)
        } else {
            st.final_elapsed_ms
        };
        return DrawerView {
            state: &st.state,
            label: &st.label,
            prompt: &st.prompt,
            reply: &st.reply,
            elapsed_ms,
            steps: st.steps.iter().collect(),
            is_live_active: live_active,
            hist_idx: if !live_active && hist_total > 0 {
                Some(0)
            } else {
                None
            },
            hist_total,
        };
    }
    if let Some(latest) = st.history.front() {
        return DrawerView {
            state: &latest.state,
            label: &latest.label,
            prompt: &latest.prompt,
            reply: &latest.reply,
            elapsed_ms: latest.elapsed_ms,
            steps: latest.steps.iter().collect(),
            is_live_active: false,
            hist_idx: Some(0),
            hist_total,
        };
    }
    DrawerView {
        state: &st.state,
        label: &st.label,
        prompt: "",
        reply: "",
        elapsed_ms: st.final_elapsed_ms,
        steps: Vec::new(),
        is_live_active: false,
        hist_idx: None,
        hist_total,
    }
}

pub(crate) fn build_copyable_text(st: &HudVisualState) -> String {
    let view = resolve_drawer_view(st);
    if !view.reply.trim().is_empty() {
        return view.reply.trim().to_string();
    }
    let mut parts = Vec::new();
    if !view.prompt.trim().is_empty() {
        parts.push(format!("指令：{}", view.prompt.trim()));
    }
    if !view.steps.is_empty() {
        let lines: Vec<String> = view
            .steps
            .iter()
            .map(|s| {
                if s.detail.trim().is_empty() {
                    format!("[{:.1}s] {}", s.elapsed_ms as f64 / 1000.0, s.summary)
                } else {
                    format!(
                        "[{:.1}s] {} — {}",
                        s.elapsed_ms as f64 / 1000.0,
                        s.summary,
                        s.detail.trim()
                    )
                }
            })
            .collect();
        parts.push(lines.join("\n"));
    }
    if let Some(ref w) = st.worker {
        let mut wlines = vec![format!(
            "慢脑 {} ({}s)：{}",
            w.job_id, w.elapsed_sec, w.stage
        )];
        for rs in &w.recent_steps {
            wlines.push(format!("  - {}", rs));
        }
        parts.push(wlines.join("\n"));
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawer_view_and_copyable_text_work_cross_platform() {
        let st = HudVisualState {
            prompt: "导出季度报表".into(),
            worker: Some(WorkerHudStatus {
                running_count: 1,
                job_id: "w-1".into(),
                task_preview: "报表".into(),
                stage: "运行工具".into(),
                elapsed_sec: 12,
                recent_step: "write_file".into(),
                recent_steps: vec!["read_file".into(), "write_file".into()],
                yielded_for_fg: false,
            }),
            ..Default::default()
        };
        let text = build_copyable_text(&st);
        assert!(text.contains("导出季度报表"));
        assert!(text.contains("read_file"));
        assert!(text.contains("write_file"));
        assert!(point_in_rect(10, 20, [0, 0, 20, 30]));
        assert!(!point_in_rect(25, 20, [0, 0, 20, 30]));
    }
}
