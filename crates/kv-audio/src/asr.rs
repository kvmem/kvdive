use anyhow::{anyhow, Context, Result};
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Debug, Clone)]
pub struct AsrResult {
    pub text: String,
    pub ms: u64,
    pub audio_ms: u64,
}

struct ServerInner {
    child: Option<Child>,
    host: Option<String>,
    req_count: usize,
}

impl Drop for ServerInner {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub struct AsrServer {
    gg_dir: PathBuf,
    api_key: String,
    recycle_after: usize,
    http: Client,
    inner: Arc<Mutex<ServerInner>>,
}

impl AsrServer {
    pub fn new(gg_dir: PathBuf) -> Self {
        let recycle_after = std::env::var("DIVE_ASR_RECYCLE_REQS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(80usize)
            .max(20);
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(4))
            .build()
            .expect("asr http client");
        Self {
            gg_dir,
            api_key: uuid::Uuid::new_v4().to_string(),
            recycle_after,
            http,
            inner: Arc::new(Mutex::new(ServerInner {
                child: None,
                host: None,
                req_count: 0,
            })),
        }
    }

    pub fn gg_dir(&self) -> &Path {
        &self.gg_dir
    }

    fn kill_inner(st: &mut ServerInner) {
        st.host = None;
        if let Some(mut c) = st.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub async fn ensure_started(&self, force_restart: bool) -> Result<u64> {
        let mut st = self.inner.lock().await;
        if !force_restart {
            if let Some(c) = st.child.as_mut() {
                if c.try_wait().ok().flatten().is_none() && st.host.is_some() {
                    return Ok(0);
                }
            }
        }
        Self::kill_inner(&mut st);

        let exe = self.gg_dir.join(if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        });
        if !exe.is_file() {
            return Err(anyhow!("ASR server binary missing: {}", exe.display()));
        }

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);

        let dev = std::env::var("DIVE_ASR_DEV").unwrap_or_else(|_| "Vulkan0".into());
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&self.gg_dir)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "-m",
                "Qwen3-ASR-0.6B-Q8_0.gguf",
                "--mmproj",
                "mmproj-Qwen3-ASR-0.6B-Q8_0.gguf",
                "-dev",
                &dev,
                "-ngl",
                "99",
                "-np",
                "1",
                "-c",
                "512",
                "-b",
                "256",
                "-ub",
                "128",
                "-cram",
                "0",
                "--no-webui",
                "-t",
                "3",
            ])
            .env("LLAMA_API_KEY", &self.api_key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let t0 = Instant::now();
        let mut child = cmd.spawn().context("Failed to spawn llama-server")?;
        let host = format!("http://127.0.0.1:{}", port);

        while t0.elapsed() < Duration::from_secs(80) {
            if child.try_wait().ok().flatten().is_some() {
                return Err(anyhow!("llama-server exited during startup"));
            }
            if let Ok(r) = self
                .http
                .get(format!("{}/health", host))
                .timeout(Duration::from_millis(600))
                .send()
                .await
            {
                if r.status().is_success() {
                    st.child = Some(child);
                    st.host = Some(host);
                    st.req_count = 0;
                    return Ok(t0.elapsed().as_millis() as u64);
                }
            }
            tokio::time::sleep(Duration::from_millis(180)).await;
        }
        let _ = child.kill();
        Err(anyhow!("llama-server health timeout"))
    }

    pub async fn transcribe(
        &self,
        pcm: &[u8],
        preview: bool,
        cancel: CancellationToken,
    ) -> Result<AsrResult> {
        let should_recycle = {
            let st = self.inner.lock().await;
            !preview && st.req_count >= self.recycle_after
        };
        self.ensure_started(should_recycle).await?;

        match self.transcribe_once(pcm, cancel.clone()).await {
            Ok(r) => Ok(r),
            Err(e) if !preview && !cancel.is_cancelled() => {
                tracing::warn!(
                    "ASR error ({}), restarting llama-server and retrying once",
                    e
                );
                self.ensure_started(true).await?;
                self.transcribe_once(pcm, cancel).await
            }
            Err(e) => Err(e),
        }
    }

    async fn transcribe_once(&self, pcm: &[u8], cancel: CancellationToken) -> Result<AsrResult> {
        let host = {
            let st = self.inner.lock().await;
            st.host
                .clone()
                .ok_or_else(|| anyhow!("ASR host unavailable"))?
        };
        let t0 = Instant::now();
        let wav_b64 = base64::engine::general_purpose::STANDARD.encode(encode_wav_pcm16_16k(pcm));
        let payload = json!({
            "model": "asr",
            "temperature": 0,
            "max_tokens": 90,
            "stream": false,
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "input_audio",
                    "input_audio": { "data": wav_b64, "format": "wav" }
                }]
            }]
        });

        let req = self
            .http
            .post(format!("{}/v1/chat/completions", host))
            .header("authorization", format!("Bearer {}", self.api_key))
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(16))
            .json(&payload)
            .send();

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            r = req => r.context("ASR HTTP failed")?,
        };
        if !resp.status().is_success() {
            return Err(anyhow!("ASR HTTP {}", resp.status()));
        }
        let data: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("ASR cancelled")),
            b = resp.json() => b.context("ASR JSON decode failed")?,
        };
        if data["choices"][0]["finish_reason"].as_str() == Some("length") {
            return Err(anyhow!("ASR truncated"));
        }
        {
            let mut st = self.inner.lock().await;
            st.req_count += 1;
        }
        let raw = data["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        let text = clean_asr_text(raw);
        Ok(AsrResult {
            text,
            ms: t0.elapsed().as_millis() as u64,
            audio_ms: (pcm.len() / 32) as u64,
        })
    }

    pub async fn shutdown(&self) {
        let mut st = self.inner.lock().await;
        Self::kill_inner(&mut st);
    }
}

pub fn encode_wav_pcm16_16k(pcm: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16000u32.to_le_bytes()); // sample rate
    out.extend_from_slice(&32000u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

pub fn clean_asr_text(raw: &str) -> String {
    let after = raw.rsplit("<asr_text>").next().unwrap_or(raw).trim();
    if let Some(rest) = after.strip_prefix("language ") {
        if let Some(idx) = rest.find(char::is_whitespace) {
            return rest[idx..].trim().to_string();
        }
    }
    after.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_qwen_asr_prefix_and_builds_valid_wav() {
        assert_eq!(
            clean_asr_text("language Chinese<asr_text>打开记事本"),
            "打开记事本"
        );
        assert_eq!(clean_asr_text("language English hello"), "hello");
        let wav = encode_wav_pcm16_16k(&[0u8; 64]);
        assert_eq!(wav.len(), 108);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[36..40], b"data");
    }
}
