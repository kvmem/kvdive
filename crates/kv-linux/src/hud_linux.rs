use kv_core::types::{HaloTarget, HudEvent};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudSignal {
    Stop,
    Mute,
    Takeover,
}

#[derive(Clone)]
pub struct HudHandle;

impl HudHandle {
    pub fn start(_headless: bool, _takeover: bool, _tx: UnboundedSender<HudSignal>) -> Self {
        Self
    }

    pub fn update(&self, ev: &HudEvent) {
        tracing::debug!("hud [{}] {}: {}", ev.state, ev.label, ev.detail);
    }

    pub fn emit_halo(&self, halo: &HaloTarget) {
        tracing::debug!("halo @({},{}) {}", halo.x, halo.y, halo.label);
    }

    pub fn close(&self) {}
}
