//! Pokka 1.0 streaming TTS client (`http://192.168.4.137:8020/v1`, 24 kHz mono PCM/WAV).

use crate::config::TtsConfig;
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct PokkaTTSClient {
    http: reqwest::Client,
    cfg: TtsConfig,
}

impl PokkaTTSClient {
    pub fn new(cfg: TtsConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs_f64(cfg.timeout_s.max(2.0)))
            .build()
            .context("Failed to build reqwest client for Pokka TTS")?;
        Ok(Self { http, cfg })
    }

    fn base_v1(&self) -> &str {
        self.cfg.base_url.trim_end_matches('/')
    }

    fn base_root(&self) -> &str {
        let b = self.base_v1();
        b.strip_suffix("/v1").unwrap_or(b)
    }

    pub async fn health(&self) -> bool {
        let url = format!("{}/health", self.base_root());
        match self.http.get(&url).send().await {
            Ok(resp) => resp.status().is_success(),
            Err(_) => false,
        }
    }

    pub async fn list_voices(&self) -> Result<Value> {
        let url = format!("{}/audio/voices", self.base_v1());
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Pokka TTS /audio/voices request failed")?
            .error_for_status()
            .context("Pokka TTS /audio/voices non-2xx")?;
        resp.json().await.context("Invalid voices JSON")
    }

    pub async fn clone_voice(&self, name: &str, clip_path: &Path) -> Result<Value> {
        let bytes = tokio::fs::read(clip_path)
            .await
            .with_context(|| format!("Failed reading voice clip {}", clip_path.display()))?;
        let fname = clip_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("clip.wav")
            .to_string();
        let file_part = Part::bytes(bytes).file_name(fname);
        let form = Form::new()
            .text("name", name.to_string())
            .part("file", file_part);
        let url = format!("{}/audio/voices/clone", self.base_v1());
        let resp = self
            .http
            .post(&url)
            .multipart(form)
            .send()
            .await
            .context("Pokka TTS /audio/voices/clone failed")?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Pokka clone_voice failed ({code}): {body}");
        }
        resp.json().await.context("Invalid clone_voice JSON")
    }

    pub async fn synthesize_bytes(
        &self,
        text: &str,
        voice: Option<&str>,
        response_format: Option<&str>,
    ) -> Result<Vec<u8>> {
        let url = format!("{}/audio/speech", self.base_v1());
        let payload = json!({
            "model": self.cfg.model,
            "input": text,
            "voice": voice.unwrap_or(&self.cfg.voice),
            "response_format": response_format.unwrap_or(&self.cfg.response_format),
            "stream": false
        });
        let resp = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .context("Pokka TTS /audio/speech request failed")?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Pokka TTS failed ({code}): {body}");
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// Stream 24 kHz mono PCM from Pokka directly into PipeWire (`pw-play`) or ALSA (`aplay`).
    pub async fn speak(&self, text: &str, voice: Option<&str>) -> Result<()> {
        if !self.cfg.enabled || text.trim().is_empty() {
            return Ok(());
        }
        let url = format!("{}/audio/speech", self.base_v1());
        let payload = json!({
            "model": self.cfg.model,
            "input": text,
            "voice": voice.unwrap_or(&self.cfg.voice),
            "response_format": "pcm",
            "stream": self.cfg.stream
        });
        let resp = self
            .http
            .post(&url)
            .json(&payload)
            .send()
            .await
            .context("Pokka TTS streaming request failed")?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Pokka TTS stream failed ({code}): {body}");
        }

        let rate = self.cfg.sample_rate.to_string();
        let mut child = match Command::new("pw-play")
            .args(["--raw", "--rate", &rate, "--channels", "1", "--format", "s16", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => Command::new("aplay")
                .args(["-q", "-f", "S16_LE", "-r", &rate, "-c", "1", "-t", "raw", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("Neither pw-play nor aplay is available for audio playback")?,
        };

        if let Some(mut stdin) = child.stdin.take() {
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let data = chunk.context("Error reading Pokka TTS audio stream")?;
                stdin.write_all(&data).await?;
            }
            let _ = stdin.shutdown().await;
        }
        let _ = child.wait().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tts_lists_voices_and_synthesizes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /v1/audio/voices") {
                    let body = r#"{"voices":["alloy","nova"]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let pcm = vec![0u8; 64];
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        pcm.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&pcm).await;
                }
            }
        });

        let cfg = TtsConfig {
            base_url: format!("http://{addr}/v1"),
            ..Default::default()
        };
        let client = PokkaTTSClient::new(cfg).unwrap();
        let voices = client.list_voices().await.unwrap();
        assert_eq!(voices["voices"][0], "alloy");
        let audio = client.synthesize_bytes("hello", None, Some("pcm")).await.unwrap();
        assert_eq!(audio.len(), 64);
    }
}
