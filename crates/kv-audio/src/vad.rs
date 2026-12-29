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

/// Exact Rust port of `audio/detect.cjs`: dual-threshold Silero VAD with
/// 650ms pre-roll, rolling snapshots, and trailing RMS silence walkback.
pub struct UtteranceDetector {
    preview: Option<Box<dyn VadBackend>>,
    final_vad: Box<dyn VadBackend>,
    pre_roll_samples: usize,
    rolling_enabled: bool,
    rolling_period: usize,
    history_frames: VecDeque<Vec<u8>>,
    history_base_sample: usize,
    last_final_end: usize,
    prev_speech: bool,
    leftover: Vec<u8>,
    rolling_frames: VecDeque<Vec<u8>>,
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
            history_frames: VecDeque::with_capacity(904),
            history_base_sample: 0,
            last_final_end: 0,
            prev_speech: false,
            leftover: Vec::new(),
            rolling_frames: VecDeque::new(),
        }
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
        let model = audio_dir.join("silero_vad.onnx");
        if !model.is_file() {
            return Err(anyhow!("silero_vad.onnx not found at {}", model.display()));
        }
        let silence_ms: u64 = std::env::var("DIVE_VAD_SILENCE_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(650)
            .clamp(350, 2000);
        let silence_sec: f32 = silence_ms as f32 / 1000.0;
        let preview_sec = (silence_sec - (10.0 * 512.0 / 16000.0)).max(0.25);
        let preview = Box::new(SherpaVad::new(lib.clone(), &model, preview_sec)?);
        let final_vad = Box::new(SherpaVad::new(lib, &model, silence_sec)?);
        let pre_roll_ms = std::env::var("DIVE_VAD_PREROLL_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(650);
        let rolling = if std::env::var("DIVE_STREAM_ASR").as_deref() == Ok("0") {
            None
        } else {
            let ms = std::env::var("DIVE_STREAM_ASR_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(960);
            Some(ms)
        };
        Ok(Self::new(Some(preview), final_vad, pre_roll_ms, rolling))
    }

    fn slice_history(&self, from: usize, to: usize) -> Vec<u8> {
        if from >= to || from < self.history_base_sample {
            return Vec::new();
        }
        let f0 = (from - self.history_base_sample) / 512;
        let f1 = (to - 1 - self.history_base_sample) / 512;
        let mut out = Vec::with_capacity((to - from) * 2);
        for f in f0..=f1 {
            let Some(chunk) = self.history_frames.get(f) else {
                return Vec::new();
            };
            let s = if f == f0 {
                (from - self.history_base_sample) % 512
            } else {
                0
            };
            let e = if f == f1 {
                to - self.history_base_sample - f * 512
            } else {
                512
            };
            out.extend_from_slice(&chunk[s * 2..e * 2]);
        }
        out
    }

    fn drain_one(
        vad: &mut dyn VadBackend,
        history_base_sample: usize,
        pre_roll_samples: usize,
        last_final_end: &mut usize,
        is_final: bool,
        slice_fn: &dyn Fn(usize, usize) -> Vec<u8>,
    ) -> Vec<Vec<u8>> {
        let mut emitted = Vec::new();
        while let Some(seg) = vad.pop_segment() {
            let mut body = Vec::with_capacity(seg.samples.len() * 2);
            for &s in &seg.samples {
                let v = (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                body.extend_from_slice(&v.to_le_bytes());
            }
            let mut pcm = body;
            if seg.start > 0 && pre_roll_samples > 0 {
                let from = history_base_sample
                    .max(*last_final_end)
                    .max(seg.start.saturating_sub(pre_roll_samples));
                if from < seg.start {
                    let prefix = slice_fn(from, seg.start);
                    if !prefix.is_empty() {
                        let mut joined = Vec::with_capacity(prefix.len() + pcm.len());
                        joined.extend_from_slice(&prefix);
                        joined.extend_from_slice(&pcm);
                        pcm = joined;
                    }
                }
            }
            if is_final {
                let mut speech_end = seg.samples.len();
                let mut p = seg.samples.len();
                while p >= 512 {
                    let sum: f32 = seg.samples[p - 512..p].iter().map(|x| x * x).sum();
                    if (sum / 512.0).sqrt() > 0.015 {
                        speech_end = seg.samples.len().min(p + 1024);
                        break;
                    }
                    speech_end = p - 512;
                    p -= 512;
                }
                *last_final_end = (*last_final_end).max(seg.start + speech_end.max(512));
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
            if speech && !self.prev_speech {
                events.push(VadOutput::SpeechStart);
            }

            if let Some(preview) = self.preview.as_mut() {
                let base = self.history_base_sample;
                let pre = self.pre_roll_samples;
                let hist_ref = &self.history_frames;
                let slicer = |from: usize, to: usize| -> Vec<u8> {
                    if from >= to || from < base {
                        return Vec::new();
                    }
                    let f0 = (from - base) / 512;
                    let f1 = (to - 1 - base) / 512;
                    let mut out = Vec::with_capacity((to - from) * 2);
                    for f in f0..=f1 {
                        let Some(c) = hist_ref.get(f) else {
                            return Vec::new();
                        };
                        let s = if f == f0 { (from - base) % 512 } else { 0 };
                        let e = if f == f1 { to - base - f * 512 } else { 512 };
                        out.extend_from_slice(&c[s * 2..e * 2]);
                    }
                    out
                };
                let mut dummy_end = self.last_final_end;
                let cand =
                    Self::drain_one(preview.as_mut(), base, pre, &mut dummy_end, false, &slicer);
                for pcm in cand {
                    events.push(VadOutput::Candidate(pcm));
                }
            }

            if self.rolling_enabled {
                if !speech && self.prev_speech {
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

            let base = self.history_base_sample;
            let pre = self.pre_roll_samples;
            let hist_ref = &self.history_frames;
            let slicer = |from: usize, to: usize| -> Vec<u8> {
                if from >= to || from < base {
                    return Vec::new();
                }
                let f0 = (from - base) / 512;
                let f1 = (to - 1 - base) / 512;
                let mut out = Vec::with_capacity((to - from) * 2);
                for f in f0..=f1 {
                    let Some(c) = hist_ref.get(f) else {
                        return Vec::new();
                    };
                    let s = if f == f0 { (from - base) % 512 } else { 0 };
                    let e = if f == f1 { to - base - f * 512 } else { 512 };
                    out.extend_from_slice(&c[s * 2..e * 2]);
                }
                out
            };
            let finals = Self::drain_one(
                self.final_vad.as_mut(),
                base,
                pre,
                &mut self.last_final_end,
                true,
                &slicer,
            );
            for pcm in finals {
                events.push(VadOutput::Final(pcm));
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
        let quiet = [0u8; 1024];
        // Up to 70 x 32ms (~2.24s) covers the maximum configurable DIVE_VAD_SILENCE_MS (2000ms).
        for _ in 0..70 {
            let any_detected = self.prev_speech
                || self.final_vad.is_detected()
                || self.preview.as_ref().is_some_and(|p| p.is_detected());
            if !any_detected {
                break;
            }
            let _ = self.feed(&quiet);
        }
        self.prev_speech = false;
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
}
