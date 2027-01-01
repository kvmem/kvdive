//! macOS HUD 2.0 host backed by the cross-platform `kv_core::hud_hub::HudHub` localhost SSE/HTTP
//! server (full 60s onboarding, routines, undo snapshots, voice test, settings drawer, and
//! interactive confirmation gate). Automatically opens the HUD panel in the default browser
//! unless `--headless` or `DIVE_HUD=0` is set, with zero unsafe Objective-C FFI crashes.

use kv_core::hud_hub::HudHub;
pub use kv_core::hud_hub::HudSignal;
use kv_core::types::{
    ActivityEvent, ConfirmDecision, ConfirmRequest, HaloTarget, HudEvent, HudKvMetrics,
    WorkerHudStatus,
};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

#[derive(Clone)]
pub struct HudHandle {
    hub: Option<Arc<HudHub>>,
    pending_confirm: Arc<Mutex<Option<oneshot::Sender<ConfirmDecision>>>>,
}

impl HudHandle {
    pub fn start(headless: bool, _takeover: bool, tx: UnboundedSender<HudSignal>) -> Self {
        let pending_confirm: Arc<Mutex<Option<oneshot::Sender<ConfirmDecision>>>> =
            Arc::new(Mutex::new(None));
        let hud_disabled = headless
            || std::env::var("DIVE_HUD")
                .map(|v| v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off"))
                .unwrap_or(false);
        if hud_disabled {
            return Self {
                hub: None,
                pending_confirm,
            };
        }

        let confirm_slot = pending_confirm.clone();
        let resolver: kv_core::hud_hub::ConfirmResolver = Arc::new(move |decision| {
            if let Ok(mut guard) = confirm_slot.lock() {
                if let Some(tx_res) = guard.take() {
                    let _ = tx_res.send(decision);
                }
            }
        });

        let hub = tokio::runtime::Handle::try_current()
            .ok()
            .and_then(|rt| HudHub::start_with_handle(&rt, tx, Some(resolver)).ok())
            .map(Arc::new);

        if let Some(ref h) = hub {
            let url = h.url_for_platform("mac");
            eprintln!("[HUD] macOS HUD 2.0 ready at {}", url);
            let auto_open = std::env::var("DIVE_HUD_AUTO_OPEN")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true);
            if auto_open {
                let _ = std::process::Command::new("open").arg(&url).spawn();
            }
        }

        Self {
            hub,
            pending_confirm,
        }
    }

    pub fn update(&self, ev: &HudEvent) {
        if let Some(ref h) = self.hub {
            h.update(ev);
        }
    }

    pub fn set_audio_level(&self, level: f32) {
        if let Some(ref h) = self.hub {
            h.set_audio_level(level);
        }
    }

    pub fn set_kv_metrics(&self, metrics: HudKvMetrics) {
        if let Some(ref h) = self.hub {
            h.set_kv_metrics(metrics);
        }
    }

    pub fn set_sound_enabled(&self, enabled: bool) {
        if let Some(ref h) = self.hub {
            h.set_sound_enabled(enabled);
        }
    }

    pub fn set_hud_paused(&self, paused: bool) {
        if let Some(ref h) = self.hub {
            h.set_hud_paused(paused);
        }
    }

    pub fn set_settings(&self, settings: kv_core::hud_hub::HudSettingsState) {
        if let Some(ref h) = self.hub {
            h.set_settings(settings);
        }
    }

    pub fn set_voice_test(&self, state: Option<kv_core::hud_hub::HudVoiceTestState>) {
        if let Some(ref h) = self.hub {
            h.set_voice_test(state);
        }
    }

    pub fn set_routines(&self, routines: Vec<kv_core::hud_hub::HudRoutineView>) {
        if let Some(ref h) = self.hub {
            h.set_routines(routines);
        }
    }

    pub fn set_undo_snapshots(&self, snapshots: Vec<kv_core::hud_hub::HudUndoSnapshotView>) {
        if let Some(ref h) = self.hub {
            h.set_undo_snapshots(snapshots);
        }
    }

    pub fn set_undo_feedback(&self, feedback: Option<kv_core::hud_hub::HudUndoFeedback>) {
        if let Some(ref h) = self.hub {
            h.set_undo_feedback(feedback);
        }
    }

    pub fn set_audit_entries(&self, entries: Vec<kv_core::hud_hub::HudAuditEntryView>) {
        if let Some(ref h) = self.hub {
            h.set_audit_entries(entries);
        }
    }

    pub fn set_voice_hotkey_mode(&self, _mode: &str) {}

    pub fn ptt_shortcut_label(&self) -> Option<String> {
        None
    }

    pub fn begin_turn(&self, prompt: &str) {
        if let Some(ref h) = self.hub {
            h.begin_turn(prompt);
        }
    }

    pub fn push_activity(&self, ev: &ActivityEvent) {
        if let Some(ref h) = self.hub {
            h.push_activity(ev);
        }
    }

    pub fn finish_turn(&self, state: &str, label: &str, reply: &str, elapsed_ms: u64) {
        self.finish_turn_with_artifacts(state, label, reply, elapsed_ms, &[]);
    }

    pub fn finish_turn_with_artifacts(
        &self,
        state: &str,
        label: &str,
        reply: &str,
        elapsed_ms: u64,
        artifacts: &[String],
    ) {
        if let Some(ref h) = self.hub {
            h.finish_turn(state, label, reply, elapsed_ms, artifacts);
        }
    }

    pub fn set_worker_status(&self, status: Option<WorkerHudStatus>) {
        if let Some(ref h) = self.hub {
            h.set_worker_status(status);
        }
    }

    pub fn notify_balloon(&self, _title: &str, _body: &str) {}

    pub fn emit_halo(&self, _halo: &HaloTarget) {}

    pub fn clear_halo(&self) {}

    pub async fn request_confirmation(&self, req: &ConfirmRequest) -> ConfirmDecision {
        let Some(ref h) = self.hub else {
            return ConfirmDecision::Cancelled;
        };
        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.pending_confirm.lock() {
            *guard = Some(tx);
        }
        let timeout = std::time::Duration::from_secs(req.timeout_secs.max(15));
        h.set_confirm(
            &req.action_label,
            &req.detail,
            std::time::Instant::now() + timeout,
        );
        let decision = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(d)) => d,
            _ => ConfirmDecision::TimedOut,
        };
        if let Ok(mut guard) = self.pending_confirm.lock() {
            *guard = None;
        }
        h.clear_confirm();
        decision
    }

    pub fn confirm_button_rects_screen(&self) -> Option<([i32; 4], [i32; 4], [i32; 4])> {
        None
    }

    pub fn close(&self) {
        if let Some(ref h) = self.hub {
            h.shutdown();
        }
    }
}
