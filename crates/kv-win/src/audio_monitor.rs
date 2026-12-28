//! Lightweight Windows WASAPI default render endpoint form-factor & peak monitor.
//!
//! - Detects the active render endpoint's `PKEY_AudioEndpoint_FormFactor` (`Headphones` /
//!   `Headset` vs speakers / HDMI / line-level) so voice runtimes can automatically bypass
//!   loopback capture and acoustic echo cancellation when headphones/headsets are active.
//! - Monitors external speaker playback peak levels via `IAudioMeterInformation` +
//!   `IAudioSessionManager2` without opening an audio loopback stream, ignoring audio cues
//!   emitted by our own process.
//! - Applies a smooth release hold window (`MediaGateTracker`) so brief pauses inside
//!   videos/podcasts do not prematurely re-open the microphone.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// Normalized Windows WASAPI `PKEY_AudioEndpoint_FormFactor` classification.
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
    /// Classify a raw Windows `EndpointFormFactor` (`PKEY_AudioEndpoint_FormFactor` `u32`) value.
    pub fn from_wasapi_u32(raw: u32) -> Self {
        match raw {
            0 => Self::RemoteNetworkDevice,
            1 => Self::Speakers,
            2 => Self::LineLevel,
            3 => Self::Headphones,
            4 => Self::Microphone,
            5 => Self::Headset,
            6 => Self::Handset,
            7 => Self::UnknownDigitalPassthrough,
            8 => Self::Spdif,
            9 => Self::DigitalAudioDisplayDevice,
            _ => Self::Unknown,
        }
    }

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

    /// Parse `DIVE_MEDIA_GUARD`, returning `(mode, is_explicit)` where `is_explicit` is `true`
    /// if the environment variable was set to a non-empty value.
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

/// Summary of active WASAPI render audio sessions above the peak threshold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionSoundActivity {
    /// At least one active session belonging to the current process exceeded the threshold.
    pub self_sounding: bool,
    /// At least one active session belonging to another process (or system sounds) exceeded the threshold.
    pub other_sounding: bool,
}

/// Pure decision helper: determine whether an *external* audio source is currently sounding,
/// ignoring UI audio cues emitted by our own process.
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
        Some(act) => {
            if act.other_sounding {
                true
            } else if self_chime_active || act.self_sounding {
                false
            } else {
                // Endpoint peak is active and our process has no sounding session:
                // treat as external playback (covers streams without per-session meters).
                true
            }
        }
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
/// and holds for `hold_duration` after playback goes quiet so speech pauses inside
/// videos/podcasts never re-open the microphone prematurely.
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

    /// Observe whether external playback is currently sounding at `now`.
    /// Returns `Some(next_paused)` only when the gated state changes.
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

#[cfg(target_os = "windows")]
mod win_monitor {
    use super::*;
    use windows::core::{Interface, GUID};
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, AudioSessionStateActive, IAudioSessionControl2,
        IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

    // PKEY_AudioEndpoint_FormFactor = {1da5d803-d492-4edd-8c23-e0c0ffee7f0e}, pid 0
    const PKEY_ENDPOINT_FORM_FACTOR: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x1da5_d803_d492_4edd_8c23_e0c0_ffee_7f0e),
        pid: 0,
    };
    // PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14
    const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c_254e_df1c_4efd_8020_67d1_46a8_50e0),
        pid: 14,
    };

    struct BoundEndpoint {
        id: String,
        name: String,
        form_factor: AudioEndpointFormFactor,
        is_headphones: bool,
        meter: IAudioMeterInformation,
        session_mgr: Option<IAudioSessionManager2>,
    }

    unsafe fn get_device_id(dev: &IMMDevice) -> Option<String> {
        let raw = dev.GetId().ok()?;
        let s = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const core::ffi::c_void));
        s
    }

    unsafe fn bind_default_render(enumerator: &IMMDeviceEnumerator) -> Option<BoundEndpoint> {
        let dev = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .ok()?;
        let id = get_device_id(&dev).unwrap_or_default();
        let meter: IAudioMeterInformation = dev.Activate(CLSCTX_ALL, None).ok()?;
        let session_mgr: Option<IAudioSessionManager2> = dev.Activate(CLSCTX_ALL, None).ok();

        let mut name = String::new();
        let mut form_factor = AudioEndpointFormFactor::Unknown;
        if let Ok(store) = dev.OpenPropertyStore(STGM_READ) {
            if let Ok(val) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) {
                name = val.to_string().trim().to_string();
            }
            if let Ok(val) = store.GetValue(&PKEY_ENDPOINT_FORM_FACTOR) {
                if let Ok(ff) = u32::try_from(&val) {
                    form_factor = AudioEndpointFormFactor::from_wasapi_u32(ff);
                }
            }
        }
        let is_headphones = form_factor.is_headphone_or_headset();
        Some(BoundEndpoint {
            id,
            name,
            form_factor,
            is_headphones,
            meter,
            session_mgr,
        })
    }

    unsafe fn inspect_session_activity(
        mgr: &IAudioSessionManager2,
        my_pid: u32,
        threshold: f32,
    ) -> Option<SessionSoundActivity> {
        let sessions = mgr.GetSessionEnumerator().ok()?;
        let count = sessions.GetCount().ok()?;
        let mut activity = SessionSoundActivity::default();
        for i in 0..count {
            let Ok(ctrl) = sessions.GetSession(i) else {
                continue;
            };
            if ctrl.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            let pid = ctrl
                .cast::<IAudioSessionControl2>()
                .ok()
                .and_then(|c2| c2.GetProcessId().ok());
            let Ok(meter) = ctrl.cast::<IAudioMeterInformation>() else {
                continue;
            };
            let Ok(peak) = meter.GetPeakValue() else {
                continue;
            };
            if peak >= threshold {
                if pid == Some(my_pid) {
                    activity.self_sounding = true;
                } else {
                    activity.other_sounding = true;
                    break;
                }
            }
        }
        Some(activity)
    }

    pub fn probe_default_render_endpoint() -> Option<RenderEndpointInfo> {
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let enumerator: Option<IMMDeviceEnumerator> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
            let info = enumerator.as_ref().and_then(|en| {
                let ep = bind_default_render(en)?;
                let peak = ep.meter.GetPeakValue().unwrap_or(0.0);
                Some(RenderEndpointInfo {
                    name: ep.name,
                    form_factor: ep.form_factor,
                    is_headphones: ep.is_headphones,
                    peak,
                })
            });
            drop(enumerator);
            if com_ok {
                CoUninitialize();
            }
            info
        }
    }

    pub struct SpeakerPlaybackMonitor {
        enabled: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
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
            let ignore_headphones = mode != MediaGuardMode::AlwaysOn;

            let threshold: f32 = std::env::var("DIVE_MEDIA_PEAK_THRESHOLD")
                .ok()
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(0.012)
                .clamp(0.002, 0.25);
            let hold_ms: u64 = std::env::var("DIVE_MEDIA_HOLD_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(2500)
                .clamp(400, 15000);

            let enabled_bg = enabled.clone();
            let stop_bg = stop.clone();
            let shared_paused_bg = shared_paused.clone();

            let _ = std::thread::Builder::new()
                .name("kv-media-guard".into())
                .spawn(move || unsafe {
                    let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    let enumerator: Option<IMMDeviceEnumerator> =
                        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
                    let Some(enumerator) = enumerator else {
                        if com_ok {
                            CoUninitialize();
                        }
                        return;
                    };

                    let my_pid = std::process::id();
                    let mut tracker = MediaGateTracker::new(Duration::from_millis(hold_ms));
                    let mut endpoint = bind_default_render(&enumerator);
                    let mut last_recheck = Instant::now();

                    while !stop_bg.load(Ordering::Relaxed) {
                        let mut endpoint_changed = false;
                        if last_recheck.elapsed() >= Duration::from_millis(1000) {
                            last_recheck = Instant::now();
                            let latest_id = enumerator
                                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                                .ok()
                                .and_then(|d| get_device_id(&d));
                            let changed = match (&endpoint, &latest_id) {
                                (Some(ep), Some(id)) => ep.id != *id,
                                (None, Some(_)) | (Some(_), None) => true,
                                (None, None) => false,
                            };
                            if changed {
                                endpoint = bind_default_render(&enumerator);
                                endpoint_changed = true;
                            }
                        }

                        let active_enabled = enabled_bg.load(Ordering::Relaxed);
                        let mut fast_poll = false;
                        let (dev_name, form_factor, is_hp, sounding) = if !active_enabled {
                            (
                                endpoint.as_ref().map(|e| e.name.clone()).unwrap_or_default(),
                                endpoint
                                    .as_ref()
                                    .map(|e| e.form_factor)
                                    .unwrap_or(AudioEndpointFormFactor::Unknown),
                                endpoint.as_ref().map(|e| e.is_headphones).unwrap_or(false),
                                false,
                            )
                        } else if let Some(ref ep) = endpoint {
                            if ignore_headphones && ep.is_headphones {
                                (ep.name.clone(), ep.form_factor, true, false)
                            } else {
                                fast_poll = true;
                                let peak = match ep.meter.GetPeakValue() {
                                    Ok(v) => v,
                                    Err(_) => {
                                        endpoint = bind_default_render(&enumerator);
                                        endpoint_changed = true;
                                        0.0
                                    }
                                };
                                let s = if peak < threshold {
                                    false
                                } else {
                                    let sessions = endpoint
                                        .as_ref()
                                        .and_then(|e| e.session_mgr.as_ref())
                                        .and_then(|m| {
                                            inspect_session_activity(m, my_pid, threshold)
                                        });
                                    is_external_playback_sounding(
                                        peak,
                                        threshold,
                                        is_self_chime_active(),
                                        sessions,
                                    )
                                };
                                let (n, ff, hp) = endpoint
                                    .as_ref()
                                    .map(|e| (e.name.clone(), e.form_factor, e.is_headphones))
                                    .unwrap_or((
                                        String::new(),
                                        AudioEndpointFormFactor::Unknown,
                                        false,
                                    ));
                                (n, ff, hp, s)
                            }
                        } else {
                            (String::new(), AudioEndpointFormFactor::Unknown, false, false)
                        };

                        let next = if !active_enabled || (ignore_headphones && is_hp) {
                            tracker.reset()
                        } else {
                            tracker.observe(sounding, Instant::now())
                        };

                        if next.is_some() || endpoint_changed {
                            let paused = tracker.is_paused();
                            shared_paused_bg.store(paused, Ordering::SeqCst);
                            let _ = tx.send(PlaybackGateEvent {
                                paused,
                                device_name: dev_name,
                                form_factor,
                                is_headphones: is_hp,
                                endpoint_changed,
                            });
                        }

                        std::thread::sleep(Duration::from_millis(if fast_poll { 30 } else { 150 }));
                    }

                    drop(endpoint);
                    drop(enumerator);
                    if com_ok {
                        CoUninitialize();
                    }
                });

            Self { enabled, stop }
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
        }
    }
}

#[cfg(not(target_os = "windows"))]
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

#[cfg(target_os = "windows")]
pub use win_monitor::{probe_default_render_endpoint, SpeakerPlaybackMonitor};
#[cfg(not(target_os = "windows"))]
pub use stub_monitor::{probe_default_render_endpoint, SpeakerPlaybackMonitor};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_factor_classifies_headphones_headset_and_speakers() {
        let hp = AudioEndpointFormFactor::from_wasapi_u32(3);
        let hs = AudioEndpointFormFactor::from_wasapi_u32(5);
        assert_eq!(hp, AudioEndpointFormFactor::Headphones);
        assert_eq!(hs, AudioEndpointFormFactor::Headset);
        assert!(hp.is_headphone_or_headset());
        assert!(hs.is_headphone_or_headset());
        assert_eq!(hp.as_str(), "Headphones");
        assert_eq!(hs.as_str(), "Headset");

        for raw in [0u32, 1, 2, 4, 6, 7, 8, 9, 10, 999] {
            let ff = AudioEndpointFormFactor::from_wasapi_u32(raw);
            assert!(
                !ff.is_headphone_or_headset(),
                "raw form factor {} ({}) must not be treated as headphones/headset",
                raw,
                ff
            );
        }
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(1),
            AudioEndpointFormFactor::Speakers
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(9),
            AudioEndpointFormFactor::DigitalAudioDisplayDevice
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn wasapi_form_factor_constants_match_windows_sdk() {
        use windows::Win32::Media::Audio::{
            DigitalAudioDisplayDevice, Handset, Headphones, Headset, LineLevel, Microphone,
            RemoteNetworkDevice, Speakers, UnknownDigitalPassthrough, UnknownFormFactor, SPDIF,
        };
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(RemoteNetworkDevice.0 as u32),
            AudioEndpointFormFactor::RemoteNetworkDevice
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(Speakers.0 as u32),
            AudioEndpointFormFactor::Speakers
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(LineLevel.0 as u32),
            AudioEndpointFormFactor::LineLevel
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(Headphones.0 as u32),
            AudioEndpointFormFactor::Headphones
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(Microphone.0 as u32),
            AudioEndpointFormFactor::Microphone
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(Headset.0 as u32),
            AudioEndpointFormFactor::Headset
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(Handset.0 as u32),
            AudioEndpointFormFactor::Handset
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(UnknownDigitalPassthrough.0 as u32),
            AudioEndpointFormFactor::UnknownDigitalPassthrough
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(SPDIF.0 as u32),
            AudioEndpointFormFactor::Spdif
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(DigitalAudioDisplayDevice.0 as u32),
            AudioEndpointFormFactor::DigitalAudioDisplayDevice
        );
        assert_eq!(
            AudioEndpointFormFactor::from_wasapi_u32(UnknownFormFactor.0 as u32),
            AudioEndpointFormFactor::Unknown
        );
    }

    #[test]
    fn media_guard_mode_parses_all_aliases() {
        for raw in ["", "auto", "AUTO", "  auto ", "unknown"] {
            assert_eq!(MediaGuardMode::from_str_lossy(raw), MediaGuardMode::Auto);
        }
        for raw in ["1", "on", "ON", "always", "force"] {
            assert_eq!(
                MediaGuardMode::from_str_lossy(raw),
                MediaGuardMode::AlwaysOn
            );
        }
        for raw in ["0", "off", "OFF", "false", "disabled"] {
            assert_eq!(MediaGuardMode::from_str_lossy(raw), MediaGuardMode::Off);
        }
        assert!(MediaGuardMode::Auto.is_initially_enabled());
        assert!(MediaGuardMode::AlwaysOn.is_initially_enabled());
        assert!(!MediaGuardMode::Off.is_initially_enabled());
    }

    #[test]
    fn self_process_audio_is_ignored_while_external_sessions_trigger() {
        let th = 0.012;
        // Below threshold -> never sounding
        assert!(!is_external_playback_sounding(0.005, th, false, None));
        assert!(!is_external_playback_sounding(
            0.005,
            th,
            false,
            Some(SessionSoundActivity {
                self_sounding: false,
                other_sounding: true,
            })
        ));

        // Self chime / self PID only -> ignored
        assert!(!is_external_playback_sounding(0.08, th, true, None));
        assert!(!is_external_playback_sounding(
            0.08,
            th,
            true,
            Some(SessionSoundActivity {
                self_sounding: true,
                other_sounding: false,
            })
        ));
        assert!(!is_external_playback_sounding(
            0.08,
            th,
            false,
            Some(SessionSoundActivity {
                self_sounding: true,
                other_sounding: false,
            })
        ));

        // External process sounding simultaneously with our chime -> still detected
        assert!(is_external_playback_sounding(
            0.08,
            th,
            true,
            Some(SessionSoundActivity {
                self_sounding: true,
                other_sounding: true,
            })
        ));

        // External playback without self activity -> detected even if session manager unavailable
        assert!(is_external_playback_sounding(0.08, th, false, None));
        assert!(is_external_playback_sounding(
            0.08,
            th,
            false,
            Some(SessionSoundActivity {
                self_sounding: false,
                other_sounding: false,
            })
        ));
    }

    #[test]
    fn tracker_enters_immediately_and_holds_across_brief_pauses() {
        let mut t = MediaGateTracker::new(Duration::from_millis(2000));
        let t0 = Instant::now();
        assert_eq!(t.observe(false, t0), None);
        assert!(!t.is_paused());

        // Playback starts -> immediately paused
        assert_eq!(t.observe(true, t0 + Duration::from_millis(30)), Some(true));
        assert!(t.is_paused());

        // Short speaker pause (1.2s < 2.0s hold) -> stays paused
        assert_eq!(t.observe(false, t0 + Duration::from_millis(1230)), None);
        assert!(t.is_paused());

        // Speaker resumes before hold expires -> timer resets, stays paused
        assert_eq!(t.observe(true, t0 + Duration::from_millis(1500)), None);
        assert_eq!(t.observe(false, t0 + Duration::from_millis(3499)), None);
        assert!(t.is_paused());

        // Quiet for >= 2.0s since last sound at 1500ms -> resumes hands-free
        assert_eq!(
            t.observe(false, t0 + Duration::from_millis(3500)),
            Some(false)
        );
        assert!(!t.is_paused());
    }

    #[test]
    fn tracker_reset_clears_paused_state() {
        let mut t = MediaGateTracker::new(Duration::from_millis(2000));
        let t0 = Instant::now();
        assert_eq!(t.observe(true, t0), Some(true));
        assert_eq!(t.reset(), Some(false));
        assert_eq!(t.reset(), None);
        assert!(!t.is_paused());
    }
}
