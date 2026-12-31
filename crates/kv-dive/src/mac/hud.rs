//! macOS headless-safe `HudHandle` matching the cross-platform CLI HUD interface.
//! Native AppKit/WKWebView floating HUD overlay will extend this handle in a follow-up PR.

pub use kv_core::hud_hub::HudSignal;
use kv_core::types::{
    ActivityEvent, ConfirmDecision, ConfirmRequest, HaloTarget, HudEvent, HudKvMetrics,
    WorkerHudStatus,
};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone)]
pub struct HudHandle;

impl HudHandle {
    pub fn start(_headless: bool, _takeover: bool, _tx: UnboundedSender<HudSignal>) -> Self {
        Self
    }
    pub fn update(&self, _ev: &HudEvent) {}
    pub fn set_audio_level(&self, _level: f32) {}
    pub fn set_kv_metrics(&self, _metrics: HudKvMetrics) {}
    pub fn set_sound_enabled(&self, _enabled: bool) {}
    pub fn set_hud_paused(&self, _paused: bool) {}
    pub fn set_settings(&self, _settings: kv_core::hud_hub::HudSettingsState) {}
    pub fn set_voice_test(&self, _state: Option<kv_core::hud_hub::HudVoiceTestState>) {}
    pub fn set_routines(&self, _routines: Vec<kv_core::hud_hub::HudRoutineView>) {}
    pub fn set_undo_snapshots(&self, _snapshots: Vec<kv_core::hud_hub::HudUndoSnapshotView>) {}
    pub fn set_undo_feedback(&self, _feedback: Option<kv_core::hud_hub::HudUndoFeedback>) {}
    pub fn set_voice_hotkey_mode(&self, _mode: &str) {}
    pub fn ptt_shortcut_label(&self) -> Option<String> {
        None
    }
    pub fn begin_turn(&self, _prompt: &str) {}
    pub fn push_activity(&self, _ev: &ActivityEvent) {}
    pub fn finish_turn(&self, _state: &str, _label: &str, _reply: &str, _elapsed_ms: u64) {}
    pub fn finish_turn_with_artifacts(
        &self,
        _state: &str,
        _label: &str,
        _reply: &str,
        _elapsed_ms: u64,
        _artifacts: &[String],
    ) {
    }
    pub fn set_worker_status(&self, _status: Option<WorkerHudStatus>) {}
    pub fn notify_balloon(&self, _title: &str, _body: &str) {}
    pub fn emit_halo(&self, _halo: &HaloTarget) {}
    pub fn clear_halo(&self) {}
    pub async fn request_confirmation(&self, _req: &ConfirmRequest) -> ConfirmDecision {
        ConfirmDecision::Cancelled
    }
    pub fn confirm_button_rects_screen(&self) -> Option<([i32; 4], [i32; 4], [i32; 4])> {
        None
    }
    pub fn close(&self) {}
}
