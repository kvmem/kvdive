use anyhow::{anyhow, Result};
use libloading::{Library, Symbol};
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct VadSegment {
    pub start: usize,
    pub samples: Vec<f32>,
}

pub trait VadBackend: Send {
    fn accept_waveform(&mut self, samples: &[f32]);
    fn is_detected(&self) -> bool;
    fn is_empty(&self) -> bool;
    fn pop_segment(&mut self) -> Option<VadSegment>;
}

#[repr(C)]
struct SherpaOnnxSileroVadModelConfig {
    model: *const c_char,
    threshold: f32,
    min_silence_duration: f32,
    min_speech_duration: f32,
    window_size: i32,
    max_speech_duration: f32,
}

#[repr(C)]
struct SherpaOnnxTenVadModelConfig {
    model: *const c_char,
    threshold: f32,
    min_silence_duration: f32,
    min_speech_duration: f32,
    window_size: i32,
    max_speech_duration: f32,
}

#[repr(C)]
struct SherpaOnnxVadModelConfig {
    silero_vad: SherpaOnnxSileroVadModelConfig,
    sample_rate: i32,
    num_threads: i32,
    provider: *const c_char,
    debug: i32,
    ten_vad: SherpaOnnxTenVadModelConfig,
}

#[repr(C)]
struct SherpaOnnxSpeechSegmentV1 {
    start: i32,
    samples: *const f32,
    n: i32,
}

#[repr(C)]
struct SherpaOnnxSpeechSegmentV2 {
    start: i64,
    samples: *const f32,
    n: i32,
}

type FnGetVersionStr = unsafe extern "C" fn() -> *const c_char;
type FnCreateVad = unsafe extern "C" fn(*const SherpaOnnxVadModelConfig, f32) -> *mut c_void;
type FnDestroyVad = unsafe extern "C" fn(*mut c_void);
type FnAccept = unsafe extern "C" fn(*mut c_void, *const f32, i32);
type FnEmpty = unsafe extern "C" fn(*mut c_void) -> i32;
type FnDetected = unsafe extern "C" fn(*mut c_void) -> i32;
type FnPop = unsafe extern "C" fn(*mut c_void);
type FnFront = unsafe extern "C" fn(*mut c_void) -> *const c_void;
type FnDestroySeg = unsafe extern "C" fn(*const c_void);

pub(crate) type FnCreateOfflineRecognizer = unsafe extern "C" fn(*const c_void) -> *mut c_void;
pub(crate) type FnDestroyOfflineRecognizer = unsafe extern "C" fn(*mut c_void);
pub(crate) type FnCreateOfflineStream = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
pub(crate) type FnDestroyOfflineStream = unsafe extern "C" fn(*mut c_void);
pub(crate) type FnAcceptWaveformOffline = unsafe extern "C" fn(*mut c_void, i32, *const f32, i32);
pub(crate) type FnDecodeOfflineStream = unsafe extern "C" fn(*mut c_void, *mut c_void);
pub(crate) type FnGetOfflineStreamResultJson = unsafe extern "C" fn(*mut c_void) -> *const c_char;
pub(crate) type FnDestroyOfflineStreamResultJson = unsafe extern "C" fn(*const c_char);

#[derive(Clone, Copy)]
pub(crate) struct SherpaOfflineApi {
    pub create_recognizer: FnCreateOfflineRecognizer,
    pub destroy_recognizer: FnDestroyOfflineRecognizer,
    pub create_stream: FnCreateOfflineStream,
    pub destroy_stream: FnDestroyOfflineStream,
    pub accept_waveform: FnAcceptWaveformOffline,
    pub decode_stream: FnDecodeOfflineStream,
    pub get_result_json: FnGetOfflineStreamResultJson,
    pub destroy_result_json: FnDestroyOfflineStreamResultJson,
}

pub struct SherpaLib {
    _ort: Option<Library>,
    _lib: Library,
    version: String,
    is_v2: bool,
    create: FnCreateVad,
    destroy: FnDestroyVad,
    accept: FnAccept,
    empty: FnEmpty,
    detected: FnDetected,
    pop: FnPop,
    front: FnFront,
    destroy_seg: FnDestroySeg,
    offline: Option<SherpaOfflineApi>,
}

unsafe impl Send for SherpaLib {}
unsafe impl Sync for SherpaLib {}

impl SherpaLib {
    pub fn load(dll_path: &Path) -> Result<Arc<Self>> {
        if !dll_path.is_file() {
            return Err(anyhow!(
                "sherpa-onnx library not found: {}",
                dll_path.display()
            ));
        }
        // Pre-load sibling ONNX Runtime library first so the dynamic loader binds the matching version.
        let ort_name = if cfg!(windows) {
            "onnxruntime.dll"
        } else if cfg!(target_os = "macos") {
            "libonnxruntime.dylib"
        } else {
            "libonnxruntime.so"
        };
        let ort = dll_path
            .parent()
            .map(|dir| dir.join(ort_name))
            .filter(|p| p.is_file())
            .and_then(|p| unsafe { Library::new(&p).ok() });
        #[cfg(windows)]
        let lib = unsafe {
            // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR (0x100) | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS (0x1000)
            libloading::os::windows::Library::load_with_flags(dll_path, 0x0000_1100)
                .map(Library::from)
                .or_else(|_| Library::new(dll_path))?
        };
        #[cfg(not(windows))]
        let lib = unsafe { Library::new(dll_path)? };

        unsafe {
            let version = lib
                .get::<FnGetVersionStr>(b"SherpaOnnxGetVersionStr\0")
                .ok()
                .and_then(|f| {
                    let ptr = f();
                    if ptr.is_null() {
                        None
                    } else {
                        Some(std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
                    }
                })
                .unwrap_or_default();
            let major = version
                .split('.')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1);
            let is_v2 = major >= 2;

            let create: Symbol<FnCreateVad> =
                lib.get(b"SherpaOnnxCreateVoiceActivityDetector\0")?;
            let destroy: Symbol<FnDestroyVad> =
                lib.get(b"SherpaOnnxDestroyVoiceActivityDetector\0")?;
            let accept: Symbol<FnAccept> =
                lib.get(b"SherpaOnnxVoiceActivityDetectorAcceptWaveform\0")?;
            let empty: Symbol<FnEmpty> = lib.get(b"SherpaOnnxVoiceActivityDetectorEmpty\0")?;
            let detected: Symbol<FnDetected> =
                lib.get(b"SherpaOnnxVoiceActivityDetectorDetected\0")?;
            let pop: Symbol<FnPop> = lib.get(b"SherpaOnnxVoiceActivityDetectorPop\0")?;
            let front: Symbol<FnFront> = lib.get(b"SherpaOnnxVoiceActivityDetectorFront\0")?;
            let destroy_seg: Symbol<FnDestroySeg> = lib.get(b"SherpaOnnxDestroySpeechSegment\0")?;

            let offline = (|| -> Option<SherpaOfflineApi> {
                Some(SherpaOfflineApi {
                    create_recognizer: *lib
                        .get::<FnCreateOfflineRecognizer>(b"SherpaOnnxCreateOfflineRecognizer\0")
                        .ok()?,
                    destroy_recognizer: *lib
                        .get::<FnDestroyOfflineRecognizer>(b"SherpaOnnxDestroyOfflineRecognizer\0")
                        .ok()?,
                    create_stream: *lib
                        .get::<FnCreateOfflineStream>(b"SherpaOnnxCreateOfflineStream\0")
                        .ok()?,
                    destroy_stream: *lib
                        .get::<FnDestroyOfflineStream>(b"SherpaOnnxDestroyOfflineStream\0")
                        .ok()?,
                    accept_waveform: *lib
                        .get::<FnAcceptWaveformOffline>(b"SherpaOnnxAcceptWaveformOffline\0")
                        .ok()?,
                    decode_stream: *lib
                        .get::<FnDecodeOfflineStream>(b"SherpaOnnxDecodeOfflineStream\0")
                        .ok()?,
                    get_result_json: *lib
                        .get::<FnGetOfflineStreamResultJson>(
                            b"SherpaOnnxGetOfflineStreamResultAsJson\0",
                        )
                        .ok()?,
                    destroy_result_json: *lib
                        .get::<FnDestroyOfflineStreamResultJson>(
                            b"SherpaOnnxDestroyOfflineStreamResultJson\0",
                        )
                        .ok()?,
                })
            })();

            Ok(Arc::new(Self {
                version,
                is_v2,
                create: *create,
                destroy: *destroy,
                accept: *accept,
                empty: *empty,
                detected: *detected,
                pop: *pop,
                front: *front,
                destroy_seg: *destroy_seg,
                offline,
                _ort: ort,
                _lib: lib,
            }))
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn is_v2(&self) -> bool {
        self.is_v2
    }

    pub(crate) fn offline_api(&self) -> Option<SherpaOfflineApi> {
        self.offline
    }
}

pub struct SherpaVad {
    lib: Arc<SherpaLib>,
    handle: *mut c_void,
}

unsafe impl Send for SherpaVad {}

impl SherpaVad {
    pub fn new(lib: Arc<SherpaLib>, model_path: &Path, min_silence_duration: f32) -> Result<Self> {
        let model_c = CString::new(model_path.to_string_lossy().as_bytes())?;
        let provider_c = CString::new("cpu")?;
        let threshold: f32 = std::env::var("DIVE_VAD_THRESHOLD")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.45_f32)
            .clamp(0.25_f32, 0.85_f32);
        let cfg = SherpaOnnxVadModelConfig {
            silero_vad: SherpaOnnxSileroVadModelConfig {
                model: model_c.as_ptr(),
                threshold,
                min_silence_duration,
                min_speech_duration: 0.16,
                window_size: 512,
                max_speech_duration: 20.0,
            },
            sample_rate: 16000,
            num_threads: 1,
            provider: provider_c.as_ptr(),
            debug: 0,
            ten_vad: SherpaOnnxTenVadModelConfig {
                model: std::ptr::null(),
                threshold: 0.0,
                min_silence_duration: 0.0,
                min_speech_duration: 0.0,
                window_size: 0,
                max_speech_duration: 0.0,
            },
        };
        let handle = unsafe { (lib.create)(&cfg, 32.0) };
        if handle.is_null() {
            return Err(anyhow!(
                "SherpaOnnxCreateVoiceActivityDetector returned null"
            ));
        }
        Ok(Self { lib, handle })
    }
}

impl Drop for SherpaVad {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                (self.lib.destroy)(self.handle);
            }
        }
    }
}

impl VadBackend for SherpaVad {
    fn accept_waveform(&mut self, samples: &[f32]) {
        unsafe {
            (self.lib.accept)(self.handle, samples.as_ptr(), samples.len() as i32);
        }
    }
    fn is_detected(&self) -> bool {
        unsafe { (self.lib.detected)(self.handle) != 0 }
    }
    fn is_empty(&self) -> bool {
        unsafe { (self.lib.empty)(self.handle) != 0 }
    }
    fn pop_segment(&mut self) -> Option<VadSegment> {
        if self.is_empty() {
            return None;
        }
        unsafe {
            let seg = (self.lib.front)(self.handle);
            if seg.is_null() {
                (self.lib.pop)(self.handle);
                return None;
            }
            let (start, samples_ptr, n) = if self.lib.is_v2() {
                let s = &*(seg as *const SherpaOnnxSpeechSegmentV2);
                (s.start.max(0) as usize, s.samples, s.n.max(0) as usize)
            } else {
                let s = &*(seg as *const SherpaOnnxSpeechSegmentV1);
                (s.start.max(0) as usize, s.samples, s.n.max(0) as usize)
            };
            let samples = if n > 0 && !samples_ptr.is_null() {
                std::slice::from_raw_parts(samples_ptr, n).to_vec()
            } else {
                Vec::new()
            };
            (self.lib.destroy_seg)(seg);
            (self.lib.pop)(self.handle);
            Some(VadSegment { start, samples })
        }
    }
}

pub fn find_sherpa_lib(audio_dir: &Path) -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        vec![
            audio_dir.join("node_modules/sherpa-onnx-win-x64/sherpa-onnx-c-api.dll"),
            audio_dir.join("sherpa-onnx-c-api.dll"),
            audio_dir.join("lib/sherpa-onnx-c-api.dll"),
            audio_dir.join("../sherpa-onnx-c-api.dll"),
        ]
    } else if cfg!(target_os = "macos") {
        vec![
            audio_dir.join("libsherpa-onnx-c-api.dylib"),
            audio_dir.join("lib/libsherpa-onnx-c-api.dylib"),
            audio_dir.join("node_modules/sherpa-onnx-darwin-arm64/libsherpa-onnx-c-api.dylib"),
            audio_dir.join("node_modules/sherpa-onnx-darwin-x64/libsherpa-onnx-c-api.dylib"),
            audio_dir.join("../libsherpa-onnx-c-api.dylib"),
        ]
    } else {
        vec![
            audio_dir.join("libsherpa-onnx-c-api.so"),
            audio_dir.join("lib/libsherpa-onnx-c-api.so"),
            audio_dir.join("sherpa-linux/lib/libsherpa-onnx-c-api.so"),
            audio_dir.join("node_modules/sherpa-onnx-linux-x64/libsherpa-onnx-c-api.so"),
            audio_dir.join("../libsherpa-onnx-c-api.so"),
        ]
    };
    candidates.into_iter().find(|p| p.is_file())
}

pub fn find_sherpa_dll(audio_dir: &Path) -> Option<PathBuf> {
    find_sherpa_lib(audio_dir)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VadOutput {
    SpeechStart,
    Candidate(Vec<u8>),
    Rolling(Vec<u8>),
    Final(Vec<u8>),
}

pub const DEFAULT_VAD_SILENCE_MS: u64 = 750;
pub const DEFAULT_VAD_ADAPTIVE_GRACE_MS: u64 = 450;
pub const DEFAULT_VAD_SHORT_UTTERANCE_MS: u64 = 1800;
pub const DEFAULT_VAD_MAX_SILENCE_MS: u64 = 1400;
pub const DEFAULT_VAD_PREROLL_MS: usize = 650;

fn parse_env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => {
            let t = v.trim();
            if t.is_empty() {
                default
            } else {
                t != "0"
                    && !t.eq_ignore_ascii_case("false")
                    && !t.eq_ignore_ascii_case("off")
                    && !t.eq_ignore_ascii_case("no")
            }
        }
        Err(_) => default,
    }
}

/// Configuration for adaptive pause extension inside `UtteranceDetector`.
///
/// When enabled, short utterances (`< short_utterance_ms` of active speech) or utterances whose
/// streaming preview ends with a hesitation/clause-continuation pattern automatically receive
/// an extra grace window (`grace_ms`, capped so `base_silence_ms + grace <= max_silence_ms`)
/// before finalizing. Longer completed commands and urgent short stop commands finalize with
/// zero extra wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptivePauseConfig {
    pub enabled: bool,
    pub base_silence_ms: u64,
    pub grace_ms: u64,
    pub short_utterance_ms: u64,
    pub max_silence_ms: u64,
    pub max_merges: usize,
}

impl AdaptivePauseConfig {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            base_silence_ms: DEFAULT_VAD_SILENCE_MS,
            grace_ms: 0,
            short_utterance_ms: DEFAULT_VAD_SHORT_UTTERANCE_MS,
            max_silence_ms: DEFAULT_VAD_MAX_SILENCE_MS,
            max_merges: 0,
        }
    }

    pub fn new(base_silence_ms: u64) -> Self {
        let base = base_silence_ms.clamp(300, 2500);
        let max_s = DEFAULT_VAD_MAX_SILENCE_MS.max(base);
        Self {
            enabled: true,
            base_silence_ms: base,
            grace_ms: DEFAULT_VAD_ADAPTIVE_GRACE_MS,
            short_utterance_ms: DEFAULT_VAD_SHORT_UTTERANCE_MS,
            max_silence_ms: max_s,
            max_merges: 3,
        }
    }

    pub fn from_env(base_silence_ms: u64) -> Self {
        let enabled = parse_env_bool("DIVE_VAD_ADAPTIVE_PAUSE", true);
        let base = base_silence_ms.clamp(300, 2500);
        let grace_ms = std::env::var("DIVE_VAD_ADAPTIVE_GRACE_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_VAD_ADAPTIVE_GRACE_MS)
            .clamp(0, 1200);
        let short_utterance_ms = std::env::var("DIVE_VAD_SHORT_UTTERANCE_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_VAD_SHORT_UTTERANCE_MS)
            .clamp(300, 5000);
        let max_silence_ms = std::env::var("DIVE_VAD_MAX_SILENCE_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_VAD_MAX_SILENCE_MS)
            .clamp(base, 3000);
        Self {
            enabled,
            base_silence_ms: base,
            grace_ms,
            short_utterance_ms,
            max_silence_ms,
            max_merges: 3,
        }
    }

    pub fn effective_grace_ms(&self) -> u64 {
        if !self.enabled || self.grace_ms == 0 {
            return 0;
        }
        self.grace_ms
            .min(self.max_silence_ms.saturating_sub(self.base_silence_ms))
    }

    pub fn effective_grace_frames(&self) -> usize {
        let ms = self.effective_grace_ms();
        if ms == 0 {
            0
        } else {
            (ms as usize).div_ceil(32).max(1)
        }
    }
}

/// Complete VAD tuning configuration for `UtteranceDetector::from_sherpa_lib_with_config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VadConfig {
    pub silence_ms: u64,
    pub pre_roll_ms: usize,
    pub rolling_ms: Option<usize>,
    pub adaptive: AdaptivePauseConfig,
}

impl VadConfig {
    pub fn from_env() -> Self {
        let silence_ms: u64 = std::env::var("DIVE_VAD_SILENCE_MS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(DEFAULT_VAD_SILENCE_MS)
            .clamp(300, 2500);
        let pre_roll_ms = std::env::var("DIVE_VAD_PREROLL_MS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(DEFAULT_VAD_PREROLL_MS);
        let rolling_ms = if std::env::var("DIVE_STREAM_ASR").as_deref() == Ok("0") {
            None
        } else {
            let ms = std::env::var("DIVE_STREAM_ASR_MS")
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(960);
            Some(ms)
        };
        let adaptive = AdaptivePauseConfig::from_env(silence_ms);
        Self {
            silence_ms,
            pre_roll_ms,
            rolling_ms,
            adaptive,
        }
    }
}

/// Strip punctuation and surrounding whitespace to inspect clean lexical stems.
fn strip_edge_punctuation(raw: &str) -> &str {
    raw.trim().trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '。' | '，' | ',' | '.' | '！' | '!' | '？' | '?' | '；' | ';' | '：' | ':'
                    | '、' | '…' | '~' | '～' | '"' | '\'' | '“' | '”' | '‘' | '’' | '(' | ')'
                    | '（' | '）' | '[' | ']' | '【' | '】' | '-' | '—'
            )
    })
}

/// Returns `true` for urgent short stop/cancel control words that must NEVER wait for
/// an adaptive pause grace window (keeps voice barge-in instant).
pub fn is_urgent_short_control(text: &str) -> bool {
    let clean = strip_edge_punctuation(text).to_ascii_lowercase();
    matches!(
        clean.as_str(),
        "停" | "停下"
            | "停止"
            | "停一下"
            | "别动"
            | "别动了"
            | "取消"
            | "算了"
            | "不用了"
            | "不要了"
            | "stop"
            | "cancel"
            | "abort"
            | "wait"
    )
}

/// Returns `true` when an in-progress preview transcript ends with a natural hesitation
/// or incomplete clause-continuation cue (e.g., `"嗯，接下来是我的一些。"`,
/// `"呃，帮我把当前这些PPT呃"`, `"open the"`), signaling the speaker is mid-thought.
pub fn has_continuation_cue(text: &str) -> bool {
    let clean = strip_edge_punctuation(text);
    if clean.is_empty() || is_urgent_short_control(clean) {
        return false;
    }
    const ZH_CONTINUATION_SUFFIXES: &[&str] = &[
        "嗯",
        "呃",
        "额",
        "啊",
        "那个",
        "这个",
        "就是",
        "然后",
        "接下来",
        "并且",
        "而且",
        "或者",
        "但是",
        "不过",
        "如果",
        "因为",
        "所以",
        "还有",
        "另外",
        "以及",
        "先把",
        "再把",
        "帮我把",
        "帮我",
        "给我",
        "的一些",
        "一些",
        "里面",
        "里的",
        "里的这",
        "把",
        "的",
        "改成",
        "换成",
        "变成",
        "变成这",
        "打开这",
    ];
    if ZH_CONTINUATION_SUFFIXES
        .iter()
        .any(|suf| clean.ends_with(suf))
    {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    if let Some(last_word) = lower.split_whitespace().last() {
        let lw = strip_edge_punctuation(last_word);
        if matches!(
            lw,
            "uh" | "um"
                | "er"
                | "erm"
                | "and"
                | "or"
                | "but"
                | "to"
                | "into"
                | "from"
                | "with"
                | "for"
                | "the"
                | "a"
                | "an"
                | "then"
                | "so"
                | "that"
                | "of"
                | "in"
                | "on"
                | "at"
        ) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Non-Command / Filler / Ambient Chatter Guard (hands-free session modes)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatterFilterReason {
    EmptyOrPunctuation,
    PureFillerOrInterjection,
    UltraShortNonCommand,
    AmbientHallucinationOrExclamation,
}

impl ChatterFilterReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmptyOrPunctuation => "empty_or_punctuation",
            Self::PureFillerOrInterjection => "pure_filler_or_interjection",
            Self::UltraShortNonCommand => "ultra_short_non_command",
            Self::AmbientHallucinationOrExclamation => "ambient_hallucination_or_exclamation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatterDecision {
    Allow,
    Filter(ChatterFilterReason),
}

impl ChatterDecision {
    pub fn is_filtered(self) -> bool {
        matches!(self, Self::Filter(_))
    }

    pub fn reason(self) -> Option<ChatterFilterReason> {
        match self {
            Self::Allow => None,
            Self::Filter(r) => Some(r),
        }
    }
}

/// Whether the hands-free non-command/filler chatter guard is active (`DIVE_CHATTER_GUARD`, default ON).
pub fn chatter_guard_enabled_from_env() -> bool {
    parse_env_bool("DIVE_CHATTER_GUARD", true)
}

/// Explicit allowlist of genuine short voice control, confirmation, negation, and navigation words
/// that must NEVER be blocked by the chatter guard.
pub fn is_protected_short_command(raw: &str) -> bool {
    let clean = strip_edge_punctuation(raw);
    if clean.is_empty() {
        return false;
    }
    let compact: String = clean
        .chars()
        .filter(|c| !c.is_whitespace() && !is_separator_punct(*c))
        .collect::<String>()
        .to_ascii_lowercase();

    const PROTECTED_EXACT: &[&str] = &[
        // Chinese control / confirm / stop / undo / navigation
        "停", "停下", "停止", "停一下", "别动", "别动了", "取消", "算了", "算了吧", "不用",
        "不用了", "不要", "不要了", "确认", "确定", "好", "好的", "对", "对的", "是", "是的",
        "行", "可以", "继续", "撤销", "重做", "重试", "返回", "后退", "前进", "关闭", "打开",
        "退出", "保存", "发送", "删除", "复制", "粘贴", "剪切", "刷新", "搜索", "截图", "放大",
        "缩小", "全屏", "静音", "闭麦", "待命", "休眠", "别听了", "不对", "不是", "换一个",
        "下一页", "上一页", "向下", "向上", "向左", "向右", "左", "右", "上", "下", "快", "慢",
        "回车", "提交", "跳过", "接受", "拒绝", "同意", "允许",
        // English control / confirm / stop / undo / navigation
        "stop", "cancel", "abort", "confirm", "yes", "no", "ok", "okay", "go", "run", "continue",
        "resume", "undo", "redo", "retry", "back", "close", "open", "save", "send", "delete",
        "copy", "paste", "cut", "refresh", "search", "mute", "pause", "wait", "next", "prev",
        "previous", "up", "down", "left", "right", "help", "sleep", "standby", "exit", "quit",
        "enter", "submit", "skip", "accept", "reject", "allow", "deny",
    ];
    if PROTECTED_EXACT.contains(&compact.as_str()) {
        return true;
    }
    // Also allow protected keyword prefixed by a single hesitation filler like "嗯，好" / "呃，停"
    for prefix in ["嗯", "呃", "额", "啊", "哦"] {
        if let Some(rest) = compact.strip_prefix(prefix) {
            if !rest.is_empty() && PROTECTED_EXACT.contains(&rest) {
                return true;
            }
        }
    }
    false
}

fn is_separator_punct(c: char) -> bool {
    matches!(
        c,
        '。' | '，' | ',' | '.' | '！' | '!' | '？' | '?' | '；' | ';' | '：' | ':' | '、'
            | '…' | '~' | '～' | '"' | '\'' | '“' | '”' | '‘' | '’' | '(' | ')' | '（' | '）'
            | '[' | ']' | '【' | '】' | '-' | '—' | '/' | '\\'
    )
}

fn is_pure_filler_token(tok: &str) -> bool {
    let lower = tok.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        // Chinese fillers / sighs / exclamations
        "嗯" | "嗯嗯" | "嗯嗯嗯" | "嗯哼" | "嗯啊" | "呃" | "呃呃" | "额" | "额额" | "啊"
            | "啊啊" | "啊啊啊" | "哦" | "哦哦" | "噢" | "噢噢" | "唉" | "唉呀" | "哎"
            | "哎呀" | "哎哟" | "哎呦" | "诶" | "欸" | "嘿" | "嘿嘿" | "哈" | "哈哈"
            | "哈哈哈" | "呵" | "呵呵" | "嘶" | "嘘" | "哼" | "呜" | "哇" | "哇塞" | "呀"
            | "哟" | "喂" | "呐" | "嘛" | "啦" | "呢" | "吧" | "咯" | "呗" | "咳" | "咳咳"
            | "那个" | "就是" | "然后" | "这个" | "好吧" | "行吧" | "卧槽" | "我去"
            | "我擦" | "天哪" | "不是吧"
            // English fillers / sighs / ambient interjections
            // Note: "yes", "no", "ok", "okay" are intentionally PROTECTED, not filtered.
            | "uh" | "um" | "umm" | "er" | "erm" | "ah" | "ahh" | "oh" | "ooh" | "hm" | "hmm"
            | "hmmm" | "mm" | "mmm" | "mhm" | "uhh" | "uhhuh" | "huh" | "ugh" | "sigh"
            | "yeah" | "yea" | "yep" | "yup" | "nah" | "nope" | "hey" | "yo" | "wow" | "whoa"
            | "oops" | "oof" | "meh" | "ha" | "haha" | "hahaha" | "lol" | "well" | "like"
            | "so" | "actually" | "basically"
    )
}

fn contains_command_action_cue(text: &str) -> bool {
    const ACTION_CUES: &[&str] = &[
        "打开", "关闭", "关掉", "启动", "切换", "搜索", "查", "找", "看", "写", "改", "换",
        "删", "保存", "发送", "新建", "创建", "复制", "粘贴", "点击", "点", "按", "输入",
        "滚动", "滑", "翻页", "截图", "运行", "执行", "帮我", "请", "把", "调", "设", "装",
        "下载", "上传", "整理", "总结", "翻译", "解释", "生成", "画", "做", "算", "问",
    ];
    ACTION_CUES.iter().any(|k| text.contains(k))
}

fn is_ambient_hallucination_or_exclamation(clean: &str, compact_lower: &str) -> bool {
    // Common ASR subtitle/silence hallucinations and short non-command self-talk exclamations
    const EXACT_CHATTER: &[&str] = &[
        "拉完了我",
        "拉完了",
        "完了我",
        "完了完了",
        "累死我了",
        "吓死我了",
        "笑死我了",
        "真是的",
        "啥玩意",
        "啥玩意儿",
        "什么鬼",
        "搞什么",
        "谢谢观看",
        "感谢观看",
        "感谢收看",
        "请订阅",
        "请点赞",
        "字幕由",
        "thankyouforwatching",
        "thanksforwatching",
        "pleasesubscribe",
        "subscribetomychannel",
        "you",
        "bye",
        "byebye",
    ];
    if EXACT_CHATTER.contains(&compact_lower) {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    lower.starts_with("thank you for watching")
        || lower.starts_with("thanks for watching")
        || lower.starts_with("subscribe to ")
        || clean.starts_with("字幕由")
        || clean.starts_with("感谢收看")
        || clean.starts_with("谢谢观看")
}

/// Evaluate whether a hands-free transcript is ambient chatter/filler/sigh that should be
/// suppressed rather than dispatched as a live desktop command.
///
/// - `audio_ms`: captured audio duration in ms (pass `0` if unknown).
/// - `rms`: normalized RMS energy in `0.0..=1.0` (pass `1.0` if unknown).
pub fn evaluate_chatter_guard(text: &str, audio_ms: u64, rms: f32) -> ChatterDecision {
    let clean = strip_edge_punctuation(text);
    if clean.is_empty() {
        return ChatterDecision::Filter(ChatterFilterReason::EmptyOrPunctuation);
    }

    // Rule 0 (Highest priority): NEVER block protected short control / confirm / cancel words!
    if is_protected_short_command(clean) {
        return ChatterDecision::Allow;
    }

    // Check if the utterance is purely whitespace/punctuation-delimited fillers/interjections
    // (e.g., "嗯", "嗯...", "Yeah.", "uh um", "啊，呃...").
    let tokens: Vec<&str> = clean
        .split(|c: char| c.is_whitespace() || is_separator_punct(c))
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return ChatterDecision::Filter(ChatterFilterReason::EmptyOrPunctuation);
    }
    if tokens.iter().all(|t| is_pure_filler_token(t)) {
        return ChatterDecision::Filter(ChatterFilterReason::PureFillerOrInterjection);
    }

    let compact_lower: String = tokens.join("").to_ascii_lowercase();
    if is_pure_filler_token(&compact_lower) {
        return ChatterDecision::Filter(ChatterFilterReason::PureFillerOrInterjection);
    }

    // Known ambient hallucinations / non-command self-talk exclamations
    if is_ambient_hallucination_or_exclamation(clean, &compact_lower) {
        return ChatterDecision::Filter(ChatterFilterReason::AmbientHallucinationOrExclamation);
    }

    // Strip leading/trailing pure filler tokens to measure substantive content length
    let mut start = 0usize;
    let mut end = tokens.len();
    while start < end && is_pure_filler_token(tokens[start]) {
        start += 1;
    }
    while end > start && is_pure_filler_token(tokens[end - 1]) {
        end -= 1;
    }
    if start >= end {
        return ChatterDecision::Filter(ChatterFilterReason::PureFillerOrInterjection);
    }
    let core_tokens = &tokens[start..end];
    let core_joined = core_tokens.join(" ");
    let core_compact: String = core_tokens.concat();
    let core_chars = core_compact.chars().count();
    let has_cjk = core_compact
        .chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));

    // Ultra-short non-command fragments (< 3 meaningful chars for CJK, or single short non-command
    // Latin token < 4 chars) that did not match the protected control allowlist.
    if has_cjk {
        if core_chars < 3 && !contains_command_action_cue(&core_compact) {
            return ChatterDecision::Filter(ChatterFilterReason::UltraShortNonCommand);
        }
        // Very brief low-energy mic bump / ambient murmur hallucination (<= 4 CJK chars,
        // no command verb/action cue, very short audio < 550ms and quiet RMS < 0.015).
        if audio_ms > 0
            && audio_ms < 550
            && rms < 0.015
            && core_chars <= 4
            && !contains_command_action_cue(&core_compact)
        {
            return ChatterDecision::Filter(ChatterFilterReason::AmbientHallucinationOrExclamation);
        }
    } else {
        // Pure Latin / ASCII utterance
        if core_tokens.len() == 1 && core_chars < 4 {
            return ChatterDecision::Filter(ChatterFilterReason::UltraShortNonCommand);
        }
        if audio_ms > 0 && audio_ms < 450 && rms < 0.012 && core_tokens.len() == 1 {
            return ChatterDecision::Filter(ChatterFilterReason::AmbientHallucinationOrExclamation);
        }
    }

    let _ = core_joined;
    ChatterDecision::Allow
}

struct PendingSegment {
    pcm: Vec<u8>,
    start_sample: usize,
    end_sample: usize,
    speech_end_global: usize,
    active_speech_samples: usize,
    grace_remaining_frames: usize,
    merges: usize,
}

struct ContinuedPrefix {
    pcm: Vec<u8>,
    start_sample: usize,
    end_sample: usize,
    active_speech_samples: usize,
    merges: usize,
}

/// Exact Rust port of `audio/detect.cjs`: dual-threshold Silero VAD with
/// 650ms pre-roll, rolling snapshots, trailing RMS silence walkback,
/// and adaptive pause extension for natural human speech.
pub struct UtteranceDetector {
    preview: Option<Box<dyn VadBackend>>,
    final_vad: Box<dyn VadBackend>,
    pre_roll_samples: usize,
    rolling_enabled: bool,
    rolling_period: usize,
    adaptive: AdaptivePauseConfig,
    history_frames: VecDeque<Vec<u8>>,
    history_base_sample: usize,
    last_final_end: usize,
    prev_speech: bool,
    utterance_open: bool,
    leftover: Vec<u8>,
    rolling_frames: VecDeque<Vec<u8>>,
    pending_final: Option<PendingSegment>,
    continued_prefix: Option<ContinuedPrefix>,
    last_preview_text: Option<String>,
    last_final_span: (usize, usize),
    last_final_merges: usize,
    total_adaptive_merges: usize,
}

impl UtteranceDetector {
    pub fn new(
        preview: Option<Box<dyn VadBackend>>,
        final_vad: Box<dyn VadBackend>,
        pre_roll_ms: usize,
        rolling_ms: Option<usize>,
    ) -> Self {
        let pre_roll_samples = pre_roll_ms.min(1500) * 16;
        let rolling_enabled = rolling_ms.is_some();
        let period = rolling_ms
            .map(|ms| ms.clamp(384, 10000).div_ceil(32).max(1))
            .unwrap_or(30);
        Self {
            preview,
            final_vad,
            pre_roll_samples,
            rolling_enabled,
            rolling_period: period,
            adaptive: AdaptivePauseConfig::disabled(),
            history_frames: VecDeque::with_capacity(904),
            history_base_sample: 0,
            last_final_end: 0,
            prev_speech: false,
            utterance_open: false,
            leftover: Vec::new(),
            rolling_frames: VecDeque::new(),
            pending_final: None,
            continued_prefix: None,
            last_preview_text: None,
            last_final_span: (0, 0),
            last_final_merges: 0,
            total_adaptive_merges: 0,
        }
    }

    /// Enable or configure adaptive pause extension on this detector.
    pub fn with_adaptive_pause(mut self, adaptive: AdaptivePauseConfig) -> Self {
        self.adaptive = adaptive;
        self
    }

    /// Feed back the latest streaming/candidate preview transcript so adaptive pause
    /// extension can grant extra grace on hesitation/clause-continuation endings and
    /// finalize immediately on urgent short stop words.
    pub fn set_last_preview_text(&mut self, text: Option<String>) {
        self.last_preview_text = text.and_then(|s| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        });
    }

    /// Sample span `(start_sample, end_sample)` at 16 kHz of the most recently emitted `Final`.
    pub fn last_final_span_samples(&self) -> (usize, usize) {
        self.last_final_span
    }

    /// Number of pause-extension merges folded into the most recently emitted `Final`.
    pub fn last_final_merge_count(&self) -> usize {
        self.last_final_merges
    }

    /// Cumulative number of pause-extension merges across the detector's lifetime.
    pub fn total_adaptive_merges(&self) -> usize {
        self.total_adaptive_merges
    }

    pub fn adaptive_config(&self) -> AdaptivePauseConfig {
        self.adaptive
    }

    pub fn from_sherpa(audio_dir: &Path) -> Result<Self> {
        let lib_path = find_sherpa_lib(audio_dir).ok_or_else(|| {
            anyhow!(
                "sherpa-onnx C-API shared library not found under {}",
                audio_dir.display()
            )
        })?;
        let lib = SherpaLib::load(&lib_path)?;
        Self::from_sherpa_lib(lib, audio_dir)
    }

    pub fn from_sherpa_lib(lib: Arc<SherpaLib>, audio_dir: &Path) -> Result<Self> {
        Self::from_sherpa_lib_with_config(lib, audio_dir, VadConfig::from_env())
    }

    pub fn from_sherpa_lib_with_config(
        lib: Arc<SherpaLib>,
        audio_dir: &Path,
        cfg: VadConfig,
    ) -> Result<Self> {
        let model = audio_dir.join("silero_vad.onnx");
        if !model.is_file() {
            return Err(anyhow!("silero_vad.onnx not found at {}", model.display()));
        }
        let silence_sec: f32 = cfg.silence_ms.clamp(300, 2500) as f32 / 1000.0;
        let preview_sec = (silence_sec - (10.0 * 512.0 / 16000.0)).max(0.25);
        let preview = Box::new(SherpaVad::new(lib.clone(), &model, preview_sec)?);
        let final_vad = Box::new(SherpaVad::new(lib, &model, silence_sec)?);
        Ok(
            Self::new(Some(preview), final_vad, cfg.pre_roll_ms, cfg.rolling_ms)
                .with_adaptive_pause(cfg.adaptive),
        )
    }

    /// Zero-dependency pure-Rust adaptive energy VAD detector used when `sherpa-onnx` /
    /// `silero_vad.onnx` are not installed on disk (e.g. instant zero-download cloud/Omni ASR).
    pub fn energy_fallback_with_config(cfg: VadConfig) -> Self {
        let silence_sec: f32 = cfg.silence_ms.clamp(300, 2500) as f32 / 1000.0;
        let preview_sec = (silence_sec - (10.0 * 512.0 / 16000.0)).max(0.25);
        let preview = Box::new(EnergyVadBackend::new(preview_sec));
        let final_vad = Box::new(EnergyVadBackend::new(silence_sec));
        Self::new(Some(preview), final_vad, cfg.pre_roll_ms, cfg.rolling_ms)
            .with_adaptive_pause(cfg.adaptive)
    }

    fn slice_history_from_parts(
        hist: &VecDeque<Vec<u8>>,
        base: usize,
        from: usize,
        to: usize,
    ) -> Vec<u8> {
        if from >= to || from < base {
            return Vec::new();
        }
        let f0 = (from - base) / 512;
        let f1 = (to - 1 - base) / 512;
        let mut out = Vec::with_capacity((to - from) * 2);
        for f in f0..=f1 {
            let Some(chunk) = hist.get(f) else {
                return Vec::new();
            };
            let s = if f == f0 { (from - base) % 512 } else { 0 };
            let e = if f == f1 { to - base - f * 512 } else { 512 };
            out.extend_from_slice(&chunk[s * 2..e * 2]);
        }
        out
    }

    fn slice_history(&self, from: usize, to: usize) -> Vec<u8> {
        Self::slice_history_from_parts(&self.history_frames, self.history_base_sample, from, to)
    }

    /// Measure `(active_speech_samples, speech_end_local_padded)` for a popped VAD segment.
    fn measure_segment_speech(samples: &[f32]) -> (usize, usize) {
        let len = samples.len();
        if len == 0 {
            return (0, 0);
        }
        let mut speech_start = 0usize;
        let mut pos = 0usize;
        while pos + 512 <= len {
            let sum: f32 = samples[pos..pos + 512].iter().map(|x| x * x).sum();
            if (sum / 512.0).sqrt() > 0.012 {
                speech_start = pos;
                break;
            }
            pos += 512;
            speech_start = pos;
        }

        let mut speech_end_raw = len;
        let mut speech_end_padded = len;
        let mut p = len;
        while p >= 512 {
            let sum: f32 = samples[p - 512..p].iter().map(|x| x * x).sum();
            if (sum / 512.0).sqrt() > 0.015 {
                speech_end_raw = p;
                speech_end_padded = len.min(p + 1024);
                break;
            }
            speech_end_raw = p - 512;
            speech_end_padded = p - 512;
            p -= 512;
        }
        let active = speech_end_raw.saturating_sub(speech_start);
        (active, speech_end_padded.max(512.min(len)))
    }

    fn compute_grace_frames(&self, active_speech_samples: usize, merges: usize) -> usize {
        if !self.adaptive.enabled {
            return 0;
        }
        let grace_frames = self.adaptive.effective_grace_frames();
        if grace_frames == 0 || merges >= self.adaptive.max_merges {
            return 0;
        }
        // Cap total merged speech to ~18 s so long monologues still dispatch promptly.
        if active_speech_samples >= 18 * 16_000 {
            return 0;
        }
        if let Some(ref preview) = self.last_preview_text {
            if is_urgent_short_control(preview) {
                return 0;
            }
            if has_continuation_cue(preview) {
                return grace_frames;
            }
        }
        let active_ms = (active_speech_samples as u64) / 16;
        if active_ms < self.adaptive.short_utterance_ms {
            return grace_frames;
        }
        0
    }

    fn finalize_pending(&mut self, pending: PendingSegment) -> Vec<u8> {
        self.last_final_end = self.last_final_end.max(pending.speech_end_global);
        self.last_final_span = (pending.start_sample, pending.end_sample);
        self.last_final_merges = pending.merges;
        self.utterance_open = false;
        self.last_preview_text = None;
        pending.pcm
    }

    /// Emit any pending adaptive-pause utterance immediately (e.g. at EOF of an offline WAV).
    pub fn flush_pending(&mut self) -> Option<Vec<u8>> {
        let pending = self.pending_final.take()?;
        Some(self.finalize_pending(pending))
    }

    fn drain_preview_segments(
        vad: &mut dyn VadBackend,
        history_frames: &VecDeque<Vec<u8>>,
        history_base_sample: usize,
        pre_roll_samples: usize,
        last_final_end: usize,
    ) -> Vec<Vec<u8>> {
        let mut emitted = Vec::new();
        while let Some(seg) = vad.pop_segment() {
            let mut pcm = Vec::with_capacity(seg.samples.len() * 2);
            for &s in &seg.samples {
                let v = (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                pcm.extend_from_slice(&v.to_le_bytes());
            }
            if seg.start > 0 && pre_roll_samples > 0 {
                let from = history_base_sample
                    .max(last_final_end)
                    .max(seg.start.saturating_sub(pre_roll_samples));
                if from < seg.start {
                    let prefix =
                        Self::slice_history_from_parts(history_frames, history_base_sample, from, seg.start);
                    if !prefix.is_empty() {
                        let mut joined = Vec::with_capacity(prefix.len() + pcm.len());
                        joined.extend_from_slice(&prefix);
                        joined.extend_from_slice(&pcm);
                        pcm = joined;
                    }
                }
            }
            emitted.push(pcm);
        }
        emitted
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<VadOutput> {
        let mut buf = Vec::with_capacity(self.leftover.len() + data.len());
        buf.extend_from_slice(&self.leftover);
        buf.extend_from_slice(data);

        let mut events = Vec::new();
        let mut pos = 0usize;
        let mut frame = [0.0f32; 512];

        while pos + 1024 <= buf.len() {
            let chunk = buf[pos..pos + 1024].to_vec();
            self.history_frames.push_back(chunk.clone());
            if self.history_frames.len() > 900 {
                self.history_frames.pop_front();
                self.history_base_sample += 512;
            }
            for i in 0..512 {
                let lo = chunk[2 * i];
                let hi = chunk[2 * i + 1];
                frame[i] = i16::from_le_bytes([lo, hi]) as f32 / 32768.0;
            }
            if let Some(p) = self.preview.as_mut() {
                p.accept_waveform(&frame);
            }
            self.final_vad.accept_waveform(&frame);

            let speech = self.final_vad.is_detected();

            // If we were waiting in an adaptive grace window and speech resumed, promote the
            // pending utterance into `continued_prefix` so the resumed clause stitches seamlessly
            // without emitting a duplicate `SpeechStart`.
            if speech {
                if let Some(pending) = self.pending_final.take() {
                    self.continued_prefix = Some(ContinuedPrefix {
                        pcm: pending.pcm,
                        start_sample: pending.start_sample,
                        end_sample: pending.end_sample,
                        active_speech_samples: pending.active_speech_samples,
                        merges: pending.merges + 1,
                    });
                }
                if !self.utterance_open {
                    self.utterance_open = true;
                    self.last_preview_text = None;
                    events.push(VadOutput::SpeechStart);
                }
            }

            if let Some(preview) = self.preview.as_mut() {
                let cand = Self::drain_preview_segments(
                    preview.as_mut(),
                    &self.history_frames,
                    self.history_base_sample,
                    self.pre_roll_samples,
                    self.last_final_end,
                );
                for pcm in cand {
                    events.push(VadOutput::Candidate(pcm));
                }
            }

            if self.rolling_enabled {
                if !speech && self.prev_speech && self.pending_final.is_none() {
                    self.rolling_frames.clear();
                }
                if !speech && self.rolling_frames.len() >= 20 {
                    self.rolling_frames.pop_front();
                }
                if self.rolling_frames.len() < 625 {
                    self.rolling_frames.push_back(chunk);
                    let preview_ok = self
                        .preview
                        .as_ref()
                        .map(|p| p.is_detected())
                        .unwrap_or(true);
                    #[allow(clippy::manual_is_multiple_of)]
                    if speech && preview_ok && self.rolling_frames.len() % self.rolling_period == 0
                    {
                        let mut joined = Vec::with_capacity(self.rolling_frames.len() * 1024);
                        for f in &self.rolling_frames {
                            joined.extend_from_slice(f);
                        }
                        events.push(VadOutput::Rolling(joined));
                    }
                }
            }

            self.prev_speech = speech;

            let mut popped_this_frame = false;
            while let Some(seg) = self.final_vad.pop_segment() {
                popped_this_frame = true;
                // If an earlier segment was still parked in `pending_final`, stitch into it.
                if let Some(pending) = self.pending_final.take() {
                    self.continued_prefix = Some(ContinuedPrefix {
                        pcm: pending.pcm,
                        start_sample: pending.start_sample,
                        end_sample: pending.end_sample,
                        active_speech_samples: pending.active_speech_samples,
                        merges: pending.merges + 1,
                    });
                }

                let (seg_active, speech_end_padded) = Self::measure_segment_speech(&seg.samples);
                let seg_end_sample = seg.start + seg.samples.len();
                let speech_end_global = seg.start + speech_end_padded;

                let mut body = Vec::with_capacity(seg.samples.len() * 2);
                for &s in &seg.samples {
                    let v = (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                    body.extend_from_slice(&v.to_le_bytes());
                }

                let (pcm, start_sample, active_speech_samples, merges) =
                    if let Some(prefix) = self.continued_prefix.take() {
                        let mut merged = prefix.pcm;
                        if seg.start > prefix.end_sample {
                            let gap = self.slice_history(prefix.end_sample, seg.start);
                            merged.extend_from_slice(&gap);
                            merged.extend_from_slice(&body);
                        } else {
                            let overlap_samples = prefix.end_sample - seg.start;
                            let skip_bytes = (overlap_samples * 2).min(body.len());
                            merged.extend_from_slice(&body[skip_bytes..]);
                        }
                        self.total_adaptive_merges += 1;
                        (
                            merged,
                            prefix.start_sample,
                            prefix.active_speech_samples + seg_active,
                            prefix.merges,
                        )
                    } else {
                        let mut pcm = body;
                        let mut start_s = seg.start;
                        if seg.start > 0 && self.pre_roll_samples > 0 {
                            let from = self
                                .history_base_sample
                                .max(self.last_final_end)
                                .max(seg.start.saturating_sub(self.pre_roll_samples));
                            if from < seg.start {
                                let prefix = self.slice_history(from, seg.start);
                                if !prefix.is_empty() {
                                    let mut joined = Vec::with_capacity(prefix.len() + pcm.len());
                                    joined.extend_from_slice(&prefix);
                                    joined.extend_from_slice(&pcm);
                                    pcm = joined;
                                    start_s = from;
                                }
                            }
                        }
                        (pcm, start_s, seg_active, 0)
                    };

                let grace_frames = self.compute_grace_frames(active_speech_samples, merges);
                if grace_frames > 0 {
                    self.pending_final = Some(PendingSegment {
                        pcm,
                        start_sample,
                        end_sample: seg_end_sample,
                        speech_end_global,
                        active_speech_samples,
                        grace_remaining_frames: grace_frames,
                        merges,
                    });
                } else {
                    let finalized = self.finalize_pending(PendingSegment {
                        pcm,
                        start_sample,
                        end_sample: seg_end_sample,
                        speech_end_global,
                        active_speech_samples,
                        grace_remaining_frames: 0,
                        merges,
                    });
                    events.push(VadOutput::Final(finalized));
                }
            }

            // Tick down any parked adaptive-pause segment on silent frames.
            if !popped_this_frame && !speech {
                let expired = if let Some(ref mut pending) = self.pending_final {
                    pending.grace_remaining_frames =
                        pending.grace_remaining_frames.saturating_sub(1);
                    pending.grace_remaining_frames == 0
                } else {
                    false
                };
                if expired {
                    if let Some(pending) = self.pending_final.take() {
                        let finalized = self.finalize_pending(pending);
                        events.push(VadOutput::Final(finalized));
                    }
                }
            }

            pos += 1024;
        }
        self.leftover = buf[pos..].to_vec();
        let _ = self.slice_history(0, 0);
        events
    }

    /// Flush any in-progress speech detection with silence frames so ambient speech
    /// captured right before a soft pause (such as HUD Settings interaction) is discarded
    /// cleanly and cannot leak into a subsequent utterance when listening resumes.
    pub fn flush_silence_reset(&mut self) {
        self.leftover.clear();
        self.rolling_frames.clear();
        self.pending_final = None;
        self.continued_prefix = None;
        self.last_preview_text = None;
        let quiet = [0u8; 1024];
        // Up to 80 x 32ms (~2.56s) covers the maximum configurable DIVE_VAD_SILENCE_MS (2500ms).
        for _ in 0..80 {
            let any_detected = self.prev_speech
                || self.utterance_open
                || self.pending_final.is_some()
                || self.final_vad.is_detected()
                || self.preview.as_ref().is_some_and(|p| p.is_detected());
            if !any_detected {
                break;
            }
            let _ = self.feed(&quiet);
        }
        self.prev_speech = false;
        self.utterance_open = false;
        self.pending_final = None;
        self.continued_prefix = None;
        self.last_preview_text = None;
        self.rolling_frames.clear();
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) struct EnergyMockVad {
        min_silence_frames: usize,
        total: usize,
        in_speech: bool,
        start: usize,
        silence_run: usize,
        buf: Vec<f32>,
        queue: VecDeque<VadSegment>,
    }

    impl EnergyMockVad {
        pub(crate) fn new(min_silence_frames: usize) -> Self {
            Self {
                min_silence_frames,
                total: 0,
                in_speech: false,
                start: 0,
                silence_run: 0,
                buf: Vec::new(),
                queue: VecDeque::new(),
            }
        }
    }

    impl VadBackend for EnergyMockVad {
        fn accept_waveform(&mut self, samples: &[f32]) {
            let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
            if rms > 0.1 {
                if !self.in_speech {
                    self.in_speech = true;
                    self.start = self.total;
                    self.buf.clear();
                }
                self.silence_run = 0;
                self.buf.extend_from_slice(samples);
            } else if self.in_speech {
                self.buf.extend_from_slice(samples);
                self.silence_run += 1;
                if self.silence_run >= self.min_silence_frames {
                    self.in_speech = false;
                    self.queue.push_back(VadSegment {
                        start: self.start,
                        samples: std::mem::take(&mut self.buf),
                    });
                }
            }
            self.total += samples.len();
        }
        fn is_detected(&self) -> bool {
            self.in_speech
        }
        fn is_empty(&self) -> bool {
            self.queue.is_empty()
        }
        fn pop_segment(&mut self) -> Option<VadSegment> {
            self.queue.pop_front()
        }
    }
}

/// Pure-Rust adaptive noise-floor RMS voice activity detector (`VadBackend`) for zero-asset
/// cloud/Omni ASR setups when `sherpa-onnx` or `silero_vad.onnx` are not installed locally.
pub struct EnergyVadBackend {
    min_silence_frames: usize,
    min_speech_frames: usize,
    max_speech_samples: usize,
    noise_floor: f32,
    sample_cursor: usize,
    in_speech: bool,
    speech_run: usize,
    silence_run: usize,
    pending_start: usize,
    pre_buf: VecDeque<Vec<f32>>,
    active_samples: Vec<f32>,
    segments: VecDeque<VadSegment>,
}

impl EnergyVadBackend {
    pub fn new(min_silence_duration_sec: f32) -> Self {
        let frames_per_sec = 16000.0 / 512.0;
        let min_silence_frames = (min_silence_duration_sec.clamp(0.2, 3.0) * frames_per_sec)
            .round()
            .max(6.0) as usize;
        Self {
            min_silence_frames,
            min_speech_frames: 2,
            max_speech_samples: 16000 * 30,
            noise_floor: 0.004,
            sample_cursor: 0,
            in_speech: false,
            speech_run: 0,
            silence_run: 0,
            pending_start: 0,
            pre_buf: VecDeque::with_capacity(8),
            active_samples: Vec::new(),
            segments: VecDeque::new(),
        }
    }

    fn flush_segment(&mut self) {
        if self.active_samples.len() >= 1600 {
            let samples = std::mem::take(&mut self.active_samples);
            self.segments.push_back(VadSegment {
                start: self.pending_start,
                samples,
            });
        } else {
            self.active_samples.clear();
        }
        self.in_speech = false;
        self.speech_run = 0;
        self.silence_run = 0;
    }
}

impl VadBackend for EnergyVadBackend {
    fn accept_waveform(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
        let rms = (sum_sq / samples.len() as f32).sqrt();
        let start_thresh = (self.noise_floor * 2.8).max(0.014);
        let cont_thresh = (self.noise_floor * 1.9).max(0.0095);

        if !self.in_speech {
            if rms >= start_thresh {
                self.speech_run += 1;
                if self.speech_run == 1 {
                    let pre_len: usize = self.pre_buf.iter().map(Vec::len).sum();
                    self.pending_start = self.sample_cursor.saturating_sub(pre_len);
                }
                if self.pre_buf.len() >= 6 {
                    self.pre_buf.pop_front();
                }
                self.pre_buf.push_back(samples.to_vec());
                if self.speech_run >= self.min_speech_frames {
                    self.in_speech = true;
                    self.silence_run = 0;
                    self.active_samples.clear();
                    while let Some(chunk) = self.pre_buf.pop_front() {
                        self.active_samples.extend_from_slice(&chunk);
                    }
                }
            } else {
                self.speech_run = 0;
                // Track slow noise floor EMA during genuine silence
                self.noise_floor = (self.noise_floor * 0.95 + rms * 0.05).clamp(0.002, 0.035);
                if self.pre_buf.len() >= 4 {
                    self.pre_buf.pop_front();
                }
                self.pre_buf.push_back(samples.to_vec());
            }
        } else {
            self.active_samples.extend_from_slice(samples);
            if rms >= cont_thresh {
                self.silence_run = 0;
            } else {
                self.silence_run += 1;
                if self.silence_run >= self.min_silence_frames
                    || self.active_samples.len() >= self.max_speech_samples
                {
                    self.flush_segment();
                }
            }
        }
        self.sample_cursor = self.sample_cursor.saturating_add(samples.len());
    }

    fn is_detected(&self) -> bool {
        self.in_speech
    }

    fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    fn pop_segment(&mut self) -> Option<VadSegment> {
        self.segments.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::EnergyMockVad;
    use super::*;

    #[test]
    fn prepends_preroll_and_walks_back_trailing_silence() {
        let mut det = UtteranceDetector::new(
            Some(Box::new(EnergyMockVad::new(2))),
            Box::new(EnergyMockVad::new(4)),
            64, // 2 frames = 1024 samples = 2048 bytes pre-roll
            None,
        );
        let quiet = vec![0u8; 1024];
        let loud: Vec<u8> = (0..512).flat_map(|_| (12000i16).to_le_bytes()).collect();

        // 5 quiet frames -> 3 loud frames -> 4 quiet frames
        let mut outs = Vec::new();
        for _ in 0..5 {
            outs.extend(det.feed(&quiet));
        }
        for _ in 0..3 {
            outs.extend(det.feed(&loud));
        }
        for _ in 0..4 {
            outs.extend(det.feed(&quiet));
        }
        assert!(outs.iter().any(|o| matches!(o, VadOutput::SpeechStart)));
        assert!(outs.iter().any(|o| matches!(o, VadOutput::Candidate(_))));
        let final_pcm = outs.iter().find_map(|o| match o {
            VadOutput::Final(b) => Some(b),
            _ => None,
        });
        let pcm = final_pcm.expect("expected final utterance");
        // 3 loud + 4 trailing quiet = 7 frames + 2 frames pre-roll = 9 frames = 9216 bytes
        assert_eq!(pcm.len(), 9 * 1024);
    }

    #[test]
    fn adaptive_pause_merges_short_utterance_across_natural_hesitation_without_duplicate_start() {
        let adaptive = AdaptivePauseConfig {
            enabled: true,
            base_silence_ms: 450,
            grace_ms: 160, // 5 frames of extra grace
            short_utterance_ms: 1800,
            max_silence_ms: 1400,
            max_merges: 3,
        };
        let mut det = UtteranceDetector::new(
            Some(Box::new(EnergyMockVad::new(2))),
            Box::new(EnergyMockVad::new(4)),
            64,
            None,
        )
        .with_adaptive_pause(adaptive);

        let quiet = vec![0u8; 1024];
        let loud: Vec<u8> = (0..512).flat_map(|_| (12000i16).to_le_bytes()).collect();

        let mut starts = 0usize;
        let mut finals = Vec::new();
        let feed_frames =
            |det: &mut UtteranceDetector, frame: &[u8], count: usize, starts: &mut usize, finals: &mut Vec<Vec<u8>>| {
                for _ in 0..count {
                    for ev in det.feed(frame) {
                        match ev {
                            VadOutput::SpeechStart => *starts += 1,
                            VadOutput::Final(b) => finals.push(b),
                            _ => {}
                        }
                    }
                }
            };

        // 4 quiet -> 6 loud (192ms < 1800ms) -> 6 quiet (exceeds base 4, inside 4+5 grace!) -> 6 loud -> 12 quiet
        feed_frames(&mut det, &quiet, 4, &mut starts, &mut finals);
        feed_frames(&mut det, &loud, 6, &mut starts, &mut finals);
        feed_frames(&mut det, &quiet, 6, &mut starts, &mut finals);
        assert!(finals.is_empty(), "should still be holding inside grace window");

        feed_frames(&mut det, &loud, 6, &mut starts, &mut finals);
        feed_frames(&mut det, &quiet, 12, &mut starts, &mut finals);

        assert_eq!(starts, 1, "merged utterance must emit exactly one SpeechStart");
        assert_eq!(finals.len(), 1, "hesitation pause must merge into a single Final");
        assert_eq!(det.last_final_merge_count(), 1);
        assert_eq!(det.total_adaptive_merges(), 1);
        // Combined PCM must contain pre-roll (2) + 6 loud + 6 gap + 6 loud + 4 trailing = 24 frames
        assert_eq!(finals[0].len(), 24 * 1024);
    }

    #[test]
    fn adaptive_pause_finalizes_long_completed_utterance_and_urgent_stop_immediately() {
        let adaptive = AdaptivePauseConfig {
            enabled: true,
            base_silence_ms: 750,
            grace_ms: 350, // 11 extra frames if triggered
            short_utterance_ms: 1800,
            max_silence_ms: 1400,
            max_merges: 3,
        };
        let mut det = UtteranceDetector::new(
            Some(Box::new(EnergyMockVad::new(2))),
            Box::new(EnergyMockVad::new(4)),
            64,
            None,
        )
        .with_adaptive_pause(adaptive);

        let quiet = vec![0u8; 1024];
        let loud: Vec<u8> = (0..512).flat_map(|_| (12000i16).to_le_bytes()).collect();

        // 1. Long completed utterance (>= 1.8s = 60 loud frames = 1920ms): finishes right at base 4 quiet frames!
        for _ in 0..60 {
            det.feed(&loud);
        }
        det.set_last_preview_text(Some("帮我把当前页面的文档保存一下".into()));
        let mut long_finals = 0usize;
        for _ in 0..4 {
            for ev in det.feed(&quiet) {
                if matches!(ev, VadOutput::Final(_)) {
                    long_finals += 1;
                }
            }
        }
        assert_eq!(
            long_finals, 1,
            "completed long utterance must finalize immediately without extra grace"
        );

        // 2. Urgent short stop command ("停"): even though < 1.8s, finalizes immediately!
        for _ in 0..4 {
            det.feed(&loud);
        }
        det.set_last_preview_text(Some("停".into()));
        let mut stop_finals = 0usize;
        for _ in 0..4 {
            for ev in det.feed(&quiet) {
                if matches!(ev, VadOutput::Final(_)) {
                    stop_finals += 1;
                }
            }
        }
        assert_eq!(
            stop_finals, 1,
            "urgent short stop command must finalize with zero extra grace"
        );

        // 3. Long utterance ending with a continuation cue ("嗯，接下来是我的一些。") STILL gets grace!
        for _ in 0..60 {
            det.feed(&loud);
        }
        det.set_last_preview_text(Some("嗯，接下来是我的一些。".into()));
        let mut cont_finals = 0usize;
        for _ in 0..4 {
            for ev in det.feed(&quiet) {
                if matches!(ev, VadOutput::Final(_)) {
                    cont_finals += 1;
                }
            }
        }
        assert_eq!(
            cont_finals, 0,
            "clause-continuation preview must hold inside grace window"
        );
        // After remaining 11 grace frames, it finalizes cleanly
        for _ in 0..11 {
            for ev in det.feed(&quiet) {
                if matches!(ev, VadOutput::Final(_)) {
                    cont_finals += 1;
                }
            }
        }
        assert_eq!(cont_finals, 1);
    }

    #[test]
    fn adaptive_pause_respects_max_silence_ms_cap() {
        let cfg = AdaptivePauseConfig {
            enabled: true,
            base_silence_ms: 1250,
            grace_ms: 350,
            short_utterance_ms: 1800,
            max_silence_ms: 1400,
            max_merges: 3,
        };
        assert_eq!(cfg.effective_grace_ms(), 150);

        let capped_zero = AdaptivePauseConfig {
            enabled: true,
            base_silence_ms: 1400,
            grace_ms: 350,
            short_utterance_ms: 1800,
            max_silence_ms: 1400,
            max_merges: 3,
        };
        assert_eq!(capped_zero.effective_grace_ms(), 0);
    }

    #[test]
    fn chatter_guard_filters_fillers_and_ambient_chatter_while_protecting_short_commands() {
        // Must NEVER block genuine short voice control / confirm / cancel words
        for cmd in [
            "停",
            "停止",
            "停下！",
            "取消",
            "确认",
            "好",
            "好的。",
            "对",
            "继续",
            "撤销",
            "嗯，停",
            "stop",
            "Stop.",
            "cancel",
            "yes",
            "no",
            "ok",
            "okay",
            "帮我把当前这页PPT里的3. Pending改成3. Shipped",
            "打开设置",
            "open terminal",
        ] {
            assert_eq!(
                evaluate_chatter_guard(cmd, 800, 0.05),
                ChatterDecision::Allow,
                "must allow genuine command {:?}",
                cmd
            );
        }

        // Must filter pure fillers, sighs, exclamations, and ultra-short ambient fragments
        for noise in [
            "",
            "...",
            "嗯",
            "嗯...",
            "呃",
            "啊",
            "哦。",
            "uh",
            "um",
            "Yeah.",
            "yeah",
            "嗯，呃...",
            "拉完了我",
            "谢谢观看",
            "我",
            "这个",
            "eh",
        ] {
            assert!(
                evaluate_chatter_guard(noise, 600, 0.04).is_filtered(),
                "expected chatter guard to filter {:?}",
                noise
            );
        }

        // Brief low-energy ambient ghost hallucination filtered, while loud longer phrase allowed
        assert!(evaluate_chatter_guard("什么东西", 400, 0.008).is_filtered());
        assert_eq!(
            evaluate_chatter_guard("什么东西", 1200, 0.05),
            ChatterDecision::Allow
        );
    }

    #[test]
    fn energy_vad_fallback_segments_speech_and_silence_without_sherpa() {
        let cfg = VadConfig {
            silence_ms: 400,
            pre_roll_ms: 160,
            rolling_ms: None,
            adaptive: AdaptivePauseConfig::disabled(),
        };
        let mut det = UtteranceDetector::energy_fallback_with_config(cfg);
        let quiet = vec![0u8; 1024];
        let loud: Vec<u8> = (0..512).flat_map(|_| (9000i16).to_le_bytes()).collect();

        // Warm noise floor with quiet frames
        for _ in 0..10 {
            assert!(det.feed(&quiet).is_empty());
        }
        let mut saw_start = false;
        let mut finals: Vec<Vec<u8>> = Vec::new();
        for _ in 0..18 {
            for ev in det.feed(&loud) {
                if matches!(ev, VadOutput::SpeechStart) {
                    saw_start = true;
                }
            }
        }
        for _ in 0..35 {
            for ev in det.feed(&quiet) {
                if let VadOutput::Final(seg) = ev {
                    finals.push(seg);
                }
            }
        }
        assert!(saw_start, "EnergyVad must detect speech onset");
        assert_eq!(finals.len(), 1, "EnergyVad must emit one clean final segment");
        assert!(finals[0].len() >= 18 * 1024 / 2);
    }
}
