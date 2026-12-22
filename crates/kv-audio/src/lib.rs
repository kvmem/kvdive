pub mod asr;
pub mod capture;
pub mod vad;

use crate::asr::AsrServer;
use crate::capture::spawn_mic_capture;
use crate::vad::{UtteranceDetector, VadOutput};
use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    MicReady(String),
    SpeechStart,
    PreviewText(String),
    Transcribing,
    Transcript {
        text: String,
        asr_ms: u64,
        reused: bool,
    },
    SpeechEmpty,
    Error(String),
}

pub struct VoicePipeline {
    muted: Arc<AtomicBool>,
    cancel: CancellationToken,
    asr: Arc<AsrServer>,
}

impl VoicePipeline {
    pub async fn start(
        audio_dir: PathBuf,
        device_key: Option<String>,
        ev_tx: mpsc::UnboundedSender<VoiceEvent>,
    ) -> Result<Self> {
        let mut detector = UtteranceDetector::from_sherpa(&audio_dir)?;
        let asr = Arc::new(AsrServer::new(audio_dir.join("gg")));
        let _ = asr.ensure_started(false).await?;

        let muted = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();

        let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<u8>>(32);
        let ev_mic = ev_tx.clone();
        let _mic_thread = spawn_mic_capture(
            device_key,
            muted.clone(),
            pcm_tx,
            cancel.clone(),
            Arc::new(move |name| {
                let _ = ev_mic.send(VoiceEvent::MicReady(name));
            }),
        );

        let asr_bg = asr.clone();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            let mut active_preview_cancel: Option<CancellationToken> = None;
            let mut cached_preview: Option<(
                Vec<u8>,
                tokio::task::JoinHandle<Result<asr::AsrResult>>,
            )> = None;

            loop {
                let chunk = tokio::select! {
                    _ = cancel_bg.cancelled() => break,
                    c = pcm_rx.recv() => match c {
                        Some(b) => b,
                        None => break,
                    }
                };
                for out in detector.feed(&chunk) {
                    match out {
                        VadOutput::SpeechStart => {
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            cached_preview = None;
                            let _ = ev_tx.send(VoiceEvent::SpeechStart);
                        }
                        VadOutput::Rolling(pcm) => {
                            if cached_preview.is_none() && active_preview_cancel.is_none() {
                                let tok = CancellationToken::new();
                                active_preview_cancel = Some(tok.clone());
                                let asr_c = asr_bg.clone();
                                let tx_c = ev_tx.clone();
                                tokio::spawn(async move {
                                    if let Ok(r) = asr_c.transcribe(&pcm, true, tok).await {
                                        if !r.text.is_empty() {
                                            let _ = tx_c.send(VoiceEvent::PreviewText(r.text));
                                        }
                                    }
                                });
                            }
                        }
                        VadOutput::Candidate(pcm) => {
                            if let Some(tok) = active_preview_cancel.take() {
                                tok.cancel();
                            }
                            let tok = CancellationToken::new();
                            active_preview_cancel = Some(tok.clone());
                            let asr_c = asr_bg.clone();
                            let pcm_clone = pcm.clone();
                            let tx_c = ev_tx.clone();
                            let handle = tokio::spawn(async move {
                                let r = asr_c.transcribe(&pcm_clone, true, tok).await;
                                if let Ok(ref ok) = r {
                                    if !ok.text.is_empty() {
                                        let _ = tx_c.send(VoiceEvent::PreviewText(ok.text.clone()));
                                    }
                                }
                                r
                            });
                            cached_preview = Some((pcm, handle));
                        }
                        VadOutput::Final(pcm) => {
                            let _ = ev_tx.send(VoiceEvent::Transcribing);
                            let mut reused = false;
                            let res = if let Some((cand_pcm, handle)) = cached_preview.take() {
                                if cand_pcm == pcm {
                                    reused = true;
                                    match handle.await {
                                        Ok(Ok(r)) => Ok(r),
                                        _ => {
                                            reused = false;
                                            asr_bg.transcribe(&pcm, false, cancel_bg.clone()).await
                                        }
                                    }
                                } else {
                                    if let Some(tok) = active_preview_cancel.take() {
                                        tok.cancel();
                                    }
                                    asr_bg.transcribe(&pcm, false, cancel_bg.clone()).await
                                }
                            } else {
                                if let Some(tok) = active_preview_cancel.take() {
                                    tok.cancel();
                                }
                                asr_bg.transcribe(&pcm, false, cancel_bg.clone()).await
                            };
                            active_preview_cancel = None;

                            match res {
                                Ok(r) if !r.text.is_empty() => {
                                    let _ = ev_tx.send(VoiceEvent::Transcript {
                                        text: r.text,
                                        asr_ms: r.ms,
                                        reused,
                                    });
                                }
                                Ok(_) => {
                                    let _ = ev_tx.send(VoiceEvent::SpeechEmpty);
                                }
                                Err(e) => {
                                    let _ = ev_tx.send(VoiceEvent::Error(e.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        });

        Ok(Self { muted, cancel, asr })
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::SeqCst);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::SeqCst)
    }

    pub async fn close(&self) {
        self.cancel.cancel();
        self.asr.shutdown().await;
    }
}
