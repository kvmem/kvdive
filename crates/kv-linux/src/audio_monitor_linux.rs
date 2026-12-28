//! Lightweight Linux PulseAudio / PipeWire default render sink form-factor & playback monitor.
//!
//! Mirrors `kv_win::audio_monitor` so Linux X11 gets the same headphone AEC auto-bypass and
//! speaker media peak-guard policy (`DIVE_MEDIA_GUARD=auto|on|off`) as Windows with zero extra
//! crate dependencies:
//! - Probes `pactl get-default-sink` + `pactl list sinks` to classify headphones/headsets vs
//!   speakers/HDMI/null sinks (automatically bypassing loopback & AEC when wearing headphones).
//! - Inspects active uncorked non-muted `pactl list sink-inputs` on the default sink (ignoring
//!   our own process and self-chime playback) to gate hands-free VAD during external speaker
//!   playback, with a smooth release hold window (`MediaGateTracker`).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Normalized render endpoint form-factor classification (matching Windows WASAPI taxonomy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEndpointFormFactor {
    RemoteNetworkDevice,
    Speakers,
    LineLevel,
    Headphones,
    Microphone,
    Headset,
    Handset,
    UnknownDigitalPassthrough,
    Spdif,
    DigitalAudioDisplayDevice,
    Unknown,
}

impl AudioEndpointFormFactor {
    /// True when the render endpoint is acoustically isolated from the microphone
    /// (`Headphones` or `Headset`), so loopback capture and AEC can be bypassed safely.
    pub fn is_headphone_or_headset(self) -> bool {
        matches!(self, Self::Headphones | Self::Headset)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RemoteNetworkDevice => "RemoteNetworkDevice",
            Self::Speakers => "Speakers",
            Self::LineLevel => "LineLevel",
            Self::Headphones => "Headphones",
            Self::Microphone => "Microphone",
            Self::Headset => "Headset",
            Self::Handset => "Handset",
            Self::UnknownDigitalPassthrough => "UnknownDigitalPassthrough",
            Self::Spdif => "SPDIF",
            Self::DigitalAudioDisplayDevice => "DigitalAudioDisplayDevice",
            Self::Unknown => "Unknown",
        }
    }
}

impl fmt::Display for AudioEndpointFormFactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Speaker playback peak-guard policy (`DIVE_MEDIA_GUARD=auto|on|off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaGuardMode {
    /// Gate hands-free mic when speakers are playing; skip automatically when headphones/headset are active.
    Auto,
    /// Always gate hands-free mic whenever any output device is playing (including headphones).
    AlwaysOn,
    /// Disable speaker playback peak gating.
    Off,
}

impl MediaGuardMode {
    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "disabled" => Self::Off,
            "1" | "on" | "always" | "force" => Self::AlwaysOn,
            _ => Self::Auto,
        }
    }

    pub fn from_env_with_explicit() -> (Self, bool) {
        match std::env::var("DIVE_MEDIA_GUARD") {
            Ok(raw) if !raw.trim().is_empty() => (Self::from_str_lossy(&raw), true),
            _ => (Self::Auto, false),
        }
    }

    pub fn from_env() -> Self {
        Self::from_env_with_explicit().0
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::AlwaysOn => "on",
            Self::Off => "off",
        }
    }

    pub fn is_initially_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Summary of active PulseAudio / PipeWire sink-inputs on the default output sink.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionSoundActivity {
    /// At least one active uncorked stream belongs to our own process (or self-chime).
    pub self_sounding: bool,
    /// At least one active uncorked stream belongs to another process.
    pub other_sounding: bool,
}

/// Pure decision helper matching `kv_win::is_external_playback_sounding`.
pub fn is_external_playback_sounding(
    endpoint_peak: f32,
    threshold: f32,
    self_chime_active: bool,
    sessions: Option<SessionSoundActivity>,
) -> bool {
    if endpoint_peak < threshold {
        return false;
    }
    match sessions {
        Some(act) => act.other_sounding || !(self_chime_active || act.self_sounding),
        None => !self_chime_active,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderEndpointInfo {
    pub name: String,
    pub form_factor: AudioEndpointFormFactor,
    pub is_headphones: bool,
    pub peak: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackGateEvent {
    pub paused: bool,
    pub device_name: String,
    pub form_factor: AudioEndpointFormFactor,
    pub is_headphones: bool,
    /// True when the default render endpoint itself changed (e.g. speakers <-> headphones).
    pub endpoint_changed: bool,
}

/// Pure hysteresis tracker: enters `paused` immediately on playback activity,
/// and holds for `hold_duration` after playback goes quiet so brief pauses inside
/// videos/podcasts do not prematurely re-open the microphone.
#[derive(Debug)]
pub struct MediaGateTracker {
    hold_duration: Duration,
    paused: bool,
    last_sound_at: Option<Instant>,
}

impl MediaGateTracker {
    pub fn new(hold_duration: Duration) -> Self {
        Self {
            hold_duration,
            paused: false,
            last_sound_at: None,
        }
    }

    pub fn observe(&mut self, sounding: bool, now: Instant) -> Option<bool> {
        if sounding {
            self.last_sound_at = Some(now);
            if !self.paused {
                self.paused = true;
                return Some(true);
            }
            return None;
        }
        if self.paused {
            let expired = self
                .last_sound_at
                .map(|t| now.saturating_duration_since(t) >= self.hold_duration)
                .unwrap_or(true);
            if expired {
                self.paused = false;
                self.last_sound_at = None;
                return Some(false);
            }
        }
        None
    }

    pub fn reset(&mut self) -> Option<bool> {
        self.last_sound_at = None;
        if self.paused {
            self.paused = false;
            Some(false)
        } else {
            None
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedLinuxSink {
    pub index: Option<String>,
    pub sink_name: String,
    pub description: String,
    pub state_running: bool,
    pub muted: bool,
    pub form_factor: AudioEndpointFormFactor,
}

fn unquote_pactl_prop(val: &str) -> String {
    let trimmed = val.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .to_string()
}

/// Classify a Linux PulseAudio / PipeWire sink into an `AudioEndpointFormFactor` using
/// standard properties (`device.form_factor`, `Active Port`, `device.icon_name`, sink name,
/// and description). Virtual null sinks (`auto_null` / `module-null-sink`) strictly return
/// `Unknown` so headphone AEC bypass never triggers erroneously on headless/virtual setups.
pub fn classify_linux_sink_form_factor(
    sink_name: &str,
    description: &str,
    active_port: &str,
    prop_form_factor: &str,
    prop_icon_name: &str,
    driver_or_module: &str,
) -> AudioEndpointFormFactor {
    let name_l = sink_name.to_ascii_lowercase();
    let desc_l = description.to_ascii_lowercase();
    let port_l = active_port.to_ascii_lowercase();
    let ff_l = prop_form_factor.to_ascii_lowercase();
    let icon_l = prop_icon_name.to_ascii_lowercase();
    let drv_l = driver_or_module.to_ascii_lowercase();

    if name_l == "auto_null"
        || name_l.contains("null")
        || desc_l.contains("dummy output")
        || desc_l.contains("null output")
        || desc_l.contains("伪输出")
        || drv_l.contains("module-null-sink")
    {
        return AudioEndpointFormFactor::Unknown;
    }

    // 1. Explicit active port (most accurate when user plugs/unplugs 3.5mm jack on same card)
    if port_l.contains("headset") || port_l.contains("handsfree") {
        return AudioEndpointFormFactor::Headset;
    }
    if port_l.contains("headphone") || port_l.contains("earphone") || port_l.contains("earbud") {
        return AudioEndpointFormFactor::Headphones;
    }
    if port_l.contains("hdmi") || port_l.contains("displayport") || port_l.contains("-dp") {
        return AudioEndpointFormFactor::DigitalAudioDisplayDevice;
    }
    if port_l.contains("spdif") || port_l.contains("iec958") || port_l.contains("optical") {
        return AudioEndpointFormFactor::Spdif;
    }
    if port_l.contains("speaker") {
        return AudioEndpointFormFactor::Speakers;
    }
    if port_l.contains("lineout") || port_l.contains("line-out") {
        return AudioEndpointFormFactor::LineLevel;
    }

    // 2. Device property `device.form_factor` / `device.icon_name`
    if ff_l.contains("headset") || ff_l.contains("hands-free") || icon_l.contains("headset") {
        return AudioEndpointFormFactor::Headset;
    }
    if ff_l.contains("headphone") || icon_l.contains("headphone") {
        return AudioEndpointFormFactor::Headphones;
    }
    if ff_l.contains("speaker") || ff_l.contains("internal") {
        return AudioEndpointFormFactor::Speakers;
    }
    if ff_l.contains("tv") || ff_l.contains("hdmi") || ff_l.contains("monitor") {
        return AudioEndpointFormFactor::DigitalAudioDisplayDevice;
    }
    if ff_l.contains("handset") {
        return AudioEndpointFormFactor::Handset;
    }

    // 3. Sink name / description heuristics (USB/Bluetooth headsets & earbuds)
    let combined = format!("{} {}", name_l, desc_l);
    if combined.contains("headset") || combined.contains("handsfree") {
        return AudioEndpointFormFactor::Headset;
    }
    if combined.contains("headphone")
        || combined.contains("airpods")
        || combined.contains("earbuds")
        || combined.contains("earphone")
        || combined.contains("wh-1000")
        || combined.contains("wf-1000")
        || combined.contains("buds")
    {
        return AudioEndpointFormFactor::Headphones;
    }
    if combined.contains("hdmi") || combined.contains("displayport") {
        return AudioEndpointFormFactor::DigitalAudioDisplayDevice;
    }
    if combined.contains("spdif") || combined.contains("iec958") {
        return AudioEndpointFormFactor::Spdif;
    }
    if combined.contains("speaker") || combined.contains("soundbar") {
        return AudioEndpointFormFactor::Speakers;
    }
    if name_l.starts_with("bluez_") && !combined.contains("tv") && !combined.contains("car") {
        return AudioEndpointFormFactor::Headphones;
    }

    AudioEndpointFormFactor::Unknown
}

/// Parse `pactl list sinks` output and extract the block matching `default_sink`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_pactl_default_sink(
    default_sink: &str,
    sinks_text: &str,
) -> Option<ParsedLinuxSink> {
    let target = default_sink.trim();
    if target.is_empty() {
        return None;
    }

    struct SinkAccum {
        index: Option<String>,
        name: String,
        description: String,
        state: String,
        muted: bool,
        active_port: String,
        prop_ff: String,
        prop_icon: String,
        driver: String,
    }

    impl SinkAccum {
        fn into_parsed(self) -> ParsedLinuxSink {
            let ff = classify_linux_sink_form_factor(
                &self.name,
                &self.description,
                &self.active_port,
                &self.prop_ff,
                &self.prop_icon,
                &self.driver,
            );
            let display = if !self.description.is_empty() {
                self.description
            } else {
                self.name.clone()
            };
            ParsedLinuxSink {
                index: self.index,
                sink_name: self.name,
                description: display,
                state_running: self.state.eq_ignore_ascii_case("RUNNING"),
                muted: self.muted,
                form_factor: ff,
            }
        }
    }

    let mut cur: Option<SinkAccum> = None;
    for raw_line in sinks_text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("Sink #") {
            if let Some(prev) = cur.take() {
                if prev.name == target {
                    return Some(prev.into_parsed());
                }
            }
            cur = Some(SinkAccum {
                index: Some(rest.trim().to_string()),
                name: String::new(),
                description: String::new(),
                state: String::new(),
                muted: false,
                active_port: String::new(),
                prop_ff: String::new(),
                prop_icon: String::new(),
                driver: String::new(),
            });
            continue;
        }
        let Some(ref mut acc) = cur else {
            continue;
        };
        if let Some(v) = line.strip_prefix("Name:") {
            acc.name = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Description:") {
            acc.description = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("State:") {
            acc.state = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Mute:") {
            acc.muted = v.trim().eq_ignore_ascii_case("yes");
        } else if let Some(v) = line.strip_prefix("Active Port:") {
            acc.active_port = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Driver:") {
            acc.driver = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("device.form_factor =") {
            acc.prop_ff = unquote_pactl_prop(v);
        } else if let Some(v) = line.strip_prefix("device.icon_name =") {
            acc.prop_icon = unquote_pactl_prop(v);
        }
    }
    if let Some(last) = cur {
        if last.name == target {
            return Some(last.into_parsed());
        }
    }
    None
}

/// Parse `pactl list sink-inputs` to determine whether external processes (other than `self_pid`
/// or our own chime player) currently have an active uncorked, unmuted audio stream on
/// `default_sink_index`.
pub fn parse_pactl_sink_inputs_activity(
    sink_inputs_text: &str,
    default_sink_index: Option<&str>,
    self_pid: u32,
) -> SessionSoundActivity {
    struct InputAccum {
        sink: String,
        corked: bool,
        muted: bool,
        pid: Option<u32>,
        binary: String,
        media_name: String,
    }

    fn record(
        acc: InputAccum,
        default_sink_index: Option<&str>,
        self_pid: u32,
        out: &mut SessionSoundActivity,
    ) {
        if acc.corked || acc.muted {
            return;
        }
        if let Some(want_idx) = default_sink_index {
            if !acc.sink.is_empty() && acc.sink != want_idx {
                return;
            }
        }
        let is_self_chime = acc.binary.eq_ignore_ascii_case("paplay")
            && acc.media_name.to_ascii_lowercase().contains("kvdive");
        if acc.pid == Some(self_pid) || is_self_chime {
            out.self_sounding = true;
        } else {
            out.other_sounding = true;
        }
    }

    let mut out = SessionSoundActivity::default();
    let mut cur: Option<InputAccum> = None;

    for raw_line in sink_inputs_text.lines() {
        let line = raw_line.trim();
        if line.starts_with("Sink Input #") {
            if let Some(prev) = cur.take() {
                record(prev, default_sink_index, self_pid, &mut out);
            }
            cur = Some(InputAccum {
                sink: String::new(),
                corked: false,
                muted: false,
                pid: None,
                binary: String::new(),
                media_name: String::new(),
            });
            continue;
        }
        let Some(ref mut acc) = cur else {
            continue;
        };
        if let Some(v) = line.strip_prefix("Sink:") {
            acc.sink = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Corked:") {
            acc.corked = v.trim().eq_ignore_ascii_case("yes");
        } else if let Some(v) = line.strip_prefix("Mute:") {
            acc.muted = v.trim().eq_ignore_ascii_case("yes");
        } else if let Some(v) = line.strip_prefix("application.process.id =") {
            acc.pid = unquote_pactl_prop(v).parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("application.process.binary =") {
            acc.binary = unquote_pactl_prop(v);
        } else if let Some(v) = line.strip_prefix("media.name =") {
            acc.media_name = unquote_pactl_prop(v);
        }
    }
    if let Some(last) = cur {
        record(last, default_sink_index, self_pid, &mut out);
    }
    out
}

#[cfg(target_os = "linux")]
mod linux_monitor {
    use super::*;
    use std::process::Command;

    const SOUND_PEAK_THRESHOLD: f32 = 0.012;
    const HOLD_DURATION: Duration = Duration::from_millis(1500);
    const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(350);
    const ENDPOINT_POLL_INTERVAL: Duration = Duration::from_millis(2000);

    fn run_pactl(args: &[&str]) -> Option<String> {
        let out = Command::new("pactl")
            .env("LC_ALL", "C")
            .args(args)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn probe_parsed_sink() -> Option<ParsedLinuxSink> {
        let default_sink = run_pactl(&["get-default-sink"])?;
        let sinks_text = run_pactl(&["list", "sinks"])?;
        parse_pactl_default_sink(&default_sink, &sinks_text)
    }

    fn probe_sink_activity(sink: &ParsedLinuxSink, self_chime_active: bool) -> (f32, bool) {
        if !sink.state_running || sink.muted {
            return (0.0, false);
        }
        let Some(inputs_text) = run_pactl(&["list", "sink-inputs"]) else {
            let sounding = !self_chime_active;
            return (if sounding { 0.25 } else { 0.0 }, sounding);
        };
        let act = parse_pactl_sink_inputs_activity(
            &inputs_text,
            sink.index.as_deref(),
            std::process::id(),
        );
        let raw_peak = if act.other_sounding || act.self_sounding {
            0.25
        } else {
            0.0
        };
        let sounding = is_external_playback_sounding(
            raw_peak,
            SOUND_PEAK_THRESHOLD,
            self_chime_active,
            Some(act),
        );
        (if sounding { raw_peak } else { 0.0 }, sounding)
    }

    /// One-shot probe of the default Linux PulseAudio / PipeWire render endpoint.
    pub fn probe_default_render_endpoint() -> Option<RenderEndpointInfo> {
        let sink = probe_parsed_sink()?;
        let (peak, _) = probe_sink_activity(&sink, false);
        Some(RenderEndpointInfo {
            name: sink.description,
            form_factor: sink.form_factor,
            is_headphones: sink.form_factor.is_headphone_or_headset(),
            peak,
        })
    }

    /// Background PulseAudio / PipeWire endpoint & speaker-playback monitor.
    pub struct SpeakerPlaybackMonitor {
        enabled: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl SpeakerPlaybackMonitor {
        pub fn start(
            mode: MediaGuardMode,
            peak_guard_enabled: bool,
            shared_paused: Arc<AtomicBool>,
            is_self_chime_active: Arc<dyn Fn() -> bool + Send + Sync>,
            tx: UnboundedSender<PlaybackGateEvent>,
        ) -> Self {
            let enabled = Arc::new(AtomicBool::new(
                peak_guard_enabled && mode.is_initially_enabled(),
            ));
            let stop = Arc::new(AtomicBool::new(false));
            let enabled_bg = enabled.clone();
            let stop_bg = stop.clone();

            let handle = std::thread::Builder::new()
                .name("kv-audio-guard-linux".into())
                .spawn(move || {
                    let mut tracker = MediaGateTracker::new(HOLD_DURATION);
                    let mut last_sink_key = String::new();
                    let mut last_ff = AudioEndpointFormFactor::Unknown;
                    let mut last_name = String::new();
                    let mut last_endpoint_check = Instant::now()
                        .checked_sub(ENDPOINT_POLL_INTERVAL)
                        .unwrap_or_else(Instant::now);
                    let mut cached_sink: Option<ParsedLinuxSink> = None;

                    while !stop_bg.load(Ordering::Relaxed) {
                        let armed = enabled_bg.load(Ordering::Relaxed) && mode != MediaGuardMode::Off;
                        let now = Instant::now();
                        let need_ep_refresh = cached_sink.is_none()
                            || now.saturating_duration_since(last_endpoint_check)
                                >= ENDPOINT_POLL_INTERVAL;

                        if need_ep_refresh {
                            last_endpoint_check = now;
                            cached_sink = probe_parsed_sink();
                        }

                        if let Some(ref sink) = cached_sink {
                            let is_hp = sink.form_factor.is_headphone_or_headset();
                            let ep_key = format!("{}|{}", sink.sink_name, sink.form_factor.as_str());
                            let ep_changed = !last_sink_key.is_empty() && ep_key != last_sink_key;
                            if last_sink_key.is_empty() || ep_changed {
                                last_sink_key = ep_key;
                                last_ff = sink.form_factor;
                                last_name = sink.description.clone();
                            }

                            let should_gate_this_ep =
                                armed && (mode == MediaGuardMode::AlwaysOn || !is_hp);
                            let state_changed = if should_gate_this_ep {
                                // Refresh running state quickly when actively monitoring
                                let fresh_sink = if need_ep_refresh {
                                    Some(sink.clone())
                                } else {
                                    probe_parsed_sink()
                                };
                                let sounding = fresh_sink
                                    .as_ref()
                                    .map(|s| probe_sink_activity(s, is_self_chime_active()).1)
                                    .unwrap_or(false);
                                tracker.observe(sounding, now)
                            } else {
                                tracker.reset()
                            };

                            if let Some(paused) = state_changed {
                                shared_paused.store(paused, Ordering::SeqCst);
                                let _ = tx.send(PlaybackGateEvent {
                                    paused,
                                    device_name: last_name.clone(),
                                    form_factor: last_ff,
                                    is_headphones: is_hp,
                                    endpoint_changed: ep_changed,
                                });
                            } else if ep_changed {
                                let _ = tx.send(PlaybackGateEvent {
                                    paused: tracker.is_paused(),
                                    device_name: last_name.clone(),
                                    form_factor: last_ff,
                                    is_headphones: is_hp,
                                    endpoint_changed: true,
                                });
                            }
                        } else if let Some(false) = tracker.reset() {
                            shared_paused.store(false, Ordering::SeqCst);
                            let _ = tx.send(PlaybackGateEvent {
                                paused: false,
                                device_name: String::new(),
                                form_factor: AudioEndpointFormFactor::Unknown,
                                is_headphones: false,
                                endpoint_changed: false,
                            });
                        }

                        let sleep_dur = if armed {
                            ACTIVE_POLL_INTERVAL
                        } else {
                            Duration::from_millis(500)
                        };
                        let deadline = Instant::now() + sleep_dur;
                        while !stop_bg.load(Ordering::Relaxed) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    shared_paused.store(false, Ordering::SeqCst);
                })
                .ok();

            Self {
                enabled,
                stop,
                handle,
            }
        }

        pub fn set_enabled(&self, enabled: bool) {
            self.enabled.store(enabled, Ordering::SeqCst);
        }

        pub fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }

        pub fn stop(&self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for SpeakerPlaybackMonitor {
        fn drop(&mut self) {
            self.stop();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod stub_monitor {
    use super::*;

    pub fn probe_default_render_endpoint() -> Option<RenderEndpointInfo> {
        None
    }

    pub struct SpeakerPlaybackMonitor {
        enabled: Arc<AtomicBool>,
    }

    impl SpeakerPlaybackMonitor {
        pub fn start(
            mode: MediaGuardMode,
            peak_guard_enabled: bool,
            _shared_paused: Arc<AtomicBool>,
            _is_self_chime_active: Arc<dyn Fn() -> bool + Send + Sync>,
            _tx: UnboundedSender<PlaybackGateEvent>,
        ) -> Self {
            Self {
                enabled: Arc::new(AtomicBool::new(
                    peak_guard_enabled && mode.is_initially_enabled(),
                )),
            }
        }

        pub fn set_enabled(&self, enabled: bool) {
            self.enabled.store(enabled, Ordering::SeqCst);
        }

        pub fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }

        pub fn stop(&self) {}
    }
}

#[cfg(target_os = "linux")]
pub use linux_monitor::{probe_default_render_endpoint, SpeakerPlaybackMonitor};
#[cfg(not(target_os = "linux"))]
pub use stub_monitor::{probe_default_render_endpoint, SpeakerPlaybackMonitor};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_linux_sinks_accurately_and_never_flags_auto_null_as_headphones() {
        assert_eq!(
            classify_linux_sink_form_factor(
                "auto_null",
                "Dummy Output",
                "",
                "",
                "",
                "module-null-sink"
            ),
            AudioEndpointFormFactor::Unknown
        );
        assert_eq!(
            classify_linux_sink_form_factor(
                "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "Built-in Audio Analog Stereo",
                "analog-output-headphones",
                "internal",
                "audio-card-pci",
                "PipeWire"
            ),
            AudioEndpointFormFactor::Headphones
        );
        assert_eq!(
            classify_linux_sink_form_factor(
                "alsa_output.pci-0000_00_1f.3.analog-stereo",
                "Built-in Audio Analog Stereo",
                "analog-output-speaker",
                "internal",
                "audio-card-pci",
                "PipeWire"
            ),
            AudioEndpointFormFactor::Speakers
        );
        assert_eq!(
            classify_linux_sink_form_factor(
                "alsa_output.usb-Logitech_G_PRO_X-00.analog-stereo",
                "Logitech PRO X Gaming Headset",
                "analog-output",
                "headset",
                "audio-headset",
                "PipeWire"
            ),
            AudioEndpointFormFactor::Headset
        );
        assert_eq!(
            classify_linux_sink_form_factor(
                "bluez_output.AA_BB_CC_DD_EE_FF.1",
                "WH-1000XM5",
                "headphone-output",
                "headphone",
                "audio-headphones-bluetooth",
                "PipeWire"
            ),
            AudioEndpointFormFactor::Headphones
        );
        assert_eq!(
            classify_linux_sink_form_factor(
                "alsa_output.pci-0000_01_00.1.hdmi-stereo",
                "GA102 High Definition Audio Controller",
                "hdmi-output-0",
                "",
                "",
                "PipeWire"
            ),
            AudioEndpointFormFactor::DigitalAudioDisplayDevice
        );
    }

    #[test]
    fn parses_pactl_sinks_and_distinguishes_self_vs_external_sink_inputs() {
        let sinks = r#"
Sink #42
	State: RUNNING
	Name: alsa_output.pci-0000_00_1f.3.analog-stereo
	Description: Built-in Audio Analog Stereo
	Driver: PipeWire
	Mute: no
	Properties:
		device.form_factor = "internal"
		device.icon_name = "audio-card-analog-pci"
	Active Port: analog-output-speaker

Sink #45
	State: IDLE
	Name: bluez_output.11_22_33_44_55_66.1
	Description: AirPods Pro
	Driver: PipeWire
	Mute: no
	Properties:
		device.form_factor = "headset"
	Active Port: headset-output
"#;
        let spk = parse_pactl_default_sink("alsa_output.pci-0000_00_1f.3.analog-stereo", sinks)
            .expect("speaker sink parsed");
        assert_eq!(spk.index.as_deref(), Some("42"));
        assert!(spk.state_running);
        assert!(!spk.muted);
        assert_eq!(spk.form_factor, AudioEndpointFormFactor::Speakers);
        assert!(!spk.form_factor.is_headphone_or_headset());

        let hp = parse_pactl_default_sink("bluez_output.11_22_33_44_55_66.1", sinks)
            .expect("headset sink parsed");
        assert_eq!(hp.index.as_deref(), Some("45"));
        assert!(!hp.state_running);
        assert_eq!(hp.form_factor, AudioEndpointFormFactor::Headset);
        assert!(hp.form_factor.is_headphone_or_headset());

        let inputs = r#"
Sink Input #101
	Driver: PipeWire
	Sink: 42
	Corked: no
	Mute: no
	Properties:
		application.process.id = "7777"
		application.process.binary = "kv-dive"
		media.name = "chime"

Sink Input #102
	Driver: PipeWire
	Sink: 42
	Corked: yes
	Mute: no
	Properties:
		application.process.id = "8888"
		application.process.binary = "firefox"

Sink Input #103
	Driver: PipeWire
	Sink: 45
	Corked: no
	Mute: no
	Properties:
		application.process.id = "9999"
		application.process.binary = "mpv"
"#;
        // On sink 42: #101 is self, #102 is corked, #103 is on sink 45 -> only self sounding
        let act1 = parse_pactl_sink_inputs_activity(inputs, Some("42"), 7777);
        assert!(act1.self_sounding);
        assert!(!act1.other_sounding);
        assert!(!is_external_playback_sounding(0.25, 0.012, false, Some(act1)));

        // Uncorked external Firefox stream on sink 42 -> external sounding triggers
        let inputs_ext = inputs.replace("Corked: yes", "Corked: no");
        let act2 = parse_pactl_sink_inputs_activity(&inputs_ext, Some("42"), 7777);
        assert!(act2.self_sounding);
        assert!(act2.other_sounding);
        assert!(is_external_playback_sounding(0.25, 0.012, true, Some(act2)));
    }

    #[test]
    fn media_gate_tracker_holds_through_brief_pauses_and_releases() {
        let mut tracker = MediaGateTracker::new(Duration::from_millis(1500));
        let t0 = Instant::now();
        assert_eq!(tracker.observe(false, t0), None);
        assert_eq!(tracker.observe(true, t0 + Duration::from_millis(100)), Some(true));
        assert!(tracker.is_paused());
        assert_eq!(tracker.observe(false, t0 + Duration::from_millis(900)), None);
        assert!(tracker.is_paused());
        assert_eq!(
            tracker.observe(false, t0 + Duration::from_millis(1650)),
            Some(false)
        );
        assert!(!tracker.is_paused());
    }
}
