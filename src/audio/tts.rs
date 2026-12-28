//! Pokka 1.0 streaming TTS client (`http://192.168.4.137:8020/v1`, 24 kHz mono PCM/WAV).

use crate::config::TtsConfig;
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// If `bytes` begins with a RIFF/WAVE header, return `(pcm_data_offset, sample_rate, channels)`.
pub fn parse_wav_header(bytes: &[u8]) -> Option<(usize, u32, u16)> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut channels = 1u16;
    let mut sample_rate = 24000u32;
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if id == b"fmt " && pos + 16 <= bytes.len() {
            channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
            sample_rate = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]);
        } else if id == b"data" {
            return Some((pos, sample_rate.max(8000), channels.max(1)));
        }
        pos = pos.saturating_add(sz + (sz & 1));
    }
    Some((44, sample_rate.max(8000), channels.max(1)))
}

fn spawn_raw_pcm_player(sample_rate: u32, channels: u16) -> Result<(tokio::process::Child, &'static str)> {
    let rate = sample_rate.to_string();
    let ch = channels.to_string();
    // 1. PipeWire native (`pw-play --raw --format s16`)
    if let Ok(c) = Command::new("pw-play")
        .args(["--raw", "--rate", &rate, "--channels", &ch, "--format", "s16", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        return Ok((c, "pw-play"));
    }
    // 2. PipeWire PulseAudio compat (`paplay`)
    if let Ok(c) = Command::new("paplay")
        .args([
            "--raw",
            &format!("--rate={rate}"),
            &format!("--channels={ch}"),
            "--format=s16le",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        return Ok((c, "paplay"));
    }
    // 3. ALSA fallback (`aplay`)
    let c = Command::new("aplay")
        .args(["-q", "-f", "S16_LE", "-r", &rate, "-c", &ch, "-t", "raw", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("No audio player found (need pw-play, paplay, or aplay)")?;
    Ok((c, "aplay"))
}

#[derive(Debug, Clone)]
pub struct PokkaTTSClient {
    http: reqwest::Client,
    cfg: TtsConfig,
}

impl PokkaTTSClient {
    pub fn new(cfg: TtsConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .read_timeout(Duration::from_secs_f64(cfg.timeout_s.max(20.0)))
            .tcp_nodelay(true)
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

    /// Stream 24 kHz mono PCM (or auto-stripped WAV) from Pokka directly into PipeWire (`pw-play`),
    /// `paplay`, or `aplay`. Decouples HTTP draining from playback via an unbounded channel so
    /// real-time audio playback never causes HTTP backpressure, and falls back to non-streaming WAV
    /// automatically if the server rejects or drops chunked streaming.
    pub async fn speak(&self, text: &str, voice: Option<&str>) -> Result<()> {
        self.speak_cancellable(text, voice, None).await
    }

    /// Same as `speak`, but immediately aborts HTTP streaming and kills the audio player process
    /// whenever `cancel` is set to `true` (used for instant barge-in and Stop button).
    pub async fn speak_cancellable(
        &self,
        text: &str,
        voice: Option<&str>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<()> {
        if !self.cfg.enabled || text.trim().is_empty() {
            return Ok(());
        }
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(());
        }
        let url = format!("{}/audio/speech", self.base_v1());
        let chosen_voice = voice.unwrap_or(&self.cfg.voice);

        // Try streaming PCM first if enabled; fall back to buffered WAV on any HTTP/stream error
        if self.cfg.stream {
            if let Ok(resp) = self
                .http
                .post(&url)
                .json(&json!({
                    "model": self.cfg.model,
                    "input": text,
                    "voice": chosen_voice,
                    "response_format": "pcm",
                    "stream": true
                }))
                .send()
                .await
            {
                if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Ok(());
                }
                if resp.status().is_success() {
                    if self.play_stream_decoupled(resp, cancel.clone()).await.is_ok() {
                        return Ok(());
                    }
                    if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Ok(());
                    }
                }
            }
        }

        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(());
        }

        // Rock-solid fallback: non-streaming WAV (works even if server drops chunked PCM streams)
        let resp = self
            .http
            .post(&url)
            .json(&json!({
                "model": self.cfg.model,
                "input": text,
                "voice": chosen_voice,
                "response_format": "wav",
                "stream": false
            }))
            .send()
            .await
            .context("Pokka TTS request failed")?;
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(());
        }
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Pokka TTS failed ({code}): {body}");
        }
        let bytes = resp
            .bytes()
            .await
            .context("Failed reading Pokka TTS WAV body")?;
        self.play_audio_bytes(&bytes, cancel).await
    }

    async fn play_stream_decoupled(
        &self,
        resp: reqwest::Response,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<()> {
        let mut stream = resp.bytes_stream();
        let mut head_buf: Vec<u8> = Vec::with_capacity(4096);
        while head_buf.len() < 44 {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Ok(());
            }
            match tokio::time::timeout(Duration::from_millis(250), stream.next()).await {
                Ok(Some(Ok(chunk))) => {
                    head_buf.extend_from_slice(&chunk);
                    // Start playback immediately if not a RIFF/WAVE header (raw PCM!)
                    if head_buf.len() >= 4 && &head_buf[0..4] != b"RIFF" {
                        break;
                    }
                }
                Ok(Some(Err(e))) => bail!("initial stream error: {e}"),
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        if head_buf.is_empty() {
            bail!("Pokka TTS returned 0 audio bytes");
        }
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(());
        }

        let (start_offset, rate, channels) =
            parse_wav_header(&head_buf).unwrap_or((0, self.cfg.sample_rate, 1));
        let (mut child, player_name) = spawn_raw_pcm_player(rate, channels)?;
        let stderr_pipe = child.stderr.take();
        let mut stdin = child
            .stdin
            .take()
            .context("Failed to open audio player stdin")?;

        // Decouple HTTP read from pw-play stdin so audio playback never backpressures HTTP
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        if start_offset < head_buf.len() {
            let _ = tx.send(head_buf[start_offset..].to_vec());
        }

        let writer_cancel = cancel.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(chunk) = rx.recv().await {
                if writer_cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    break;
                }
                if stdin.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
        });

        let mut total_bytes = head_buf.len();
        let mut stream_err: Option<String> = None;
        let mut cancelled = false;
        loop {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                cancelled = true;
                break;
            }
            match tokio::time::timeout(Duration::from_millis(80), stream.next()).await {
                Ok(Some(Ok(data))) => {
                    total_bytes += data.len();
                    if tx.send(data.to_vec()).is_err() {
                        break;
                    }
                }
                Ok(Some(Err(e))) => {
                    stream_err = Some(e.to_string());
                    break;
                }
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        drop(tx);
        if cancelled {
            let _ = child.kill().await;
            let _ = writer_task.await;
            let _ = child.wait().await;
            return Ok(());
        }
        let _ = writer_task.await;
        // Wait for pw-play to finish, but poll cancel so barge-in kills buffered playback instantly!
        let status = loop {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Ok(());
            }
            match child.try_wait()? {
                Some(s) => break s,
                None => tokio::time::sleep(Duration::from_millis(40)).await,
            }
        };

        // Only fail if stream died before meaningful audio arrived (some servers close chunked EOF early)
        if let Some(err) = stream_err {
            if total_bytes < 4800 {
                bail!("stream interrupted ({err})");
            }
        }
        if !status.success() {
            let mut err_txt = String::new();
            if let Some(mut se) = stderr_pipe {
                let _ = se.read_to_string(&mut err_txt).await;
            }
            bail!("{player_name} exited with {status}: {}", err_txt.trim());
        }
        Ok(())
    }

    async fn play_audio_bytes(&self, bytes: &[u8], cancel: Option<Arc<AtomicBool>>) -> Result<()> {
        if bytes.is_empty() {
            bail!("Pokka TTS returned 0 audio bytes");
        }
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(());
        }
        let (start_offset, rate, channels) =
            parse_wav_header(bytes).unwrap_or((0, self.cfg.sample_rate, 1));
        let (mut child, player_name) = spawn_raw_pcm_player(rate, channels)?;
        let stderr_pipe = child.stderr.take();
        if let Some(mut stdin) = child.stdin.take() {
            if start_offset < bytes.len() {
                // Write in small chunks so cancel kills playback almost instantly
                for chunk in bytes[start_offset..].chunks(4800) {
                    if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return Ok(());
                    }
                    if stdin.write_all(chunk).await.is_err() {
                        break;
                    }
                }
            }
            let _ = stdin.shutdown().await;
        }
        let status = loop {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Ok(());
            }
            match child.try_wait()? {
                Some(s) => break s,
                None => tokio::time::sleep(Duration::from_millis(40)).await,
            }
        };
        if !status.success() {
            let mut err_txt = String::new();
            if let Some(mut se) = stderr_pipe {
                let _ = se.read_to_string(&mut err_txt).await;
            }
            bail!("{player_name} exited with {status}: {}", err_txt.trim());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::asr::pcm16_to_wav;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_wav_header_for_playback_sniffing() {
        let wav = pcm16_to_wav(&[1u8, 2, 3, 4], 24000);
        assert_eq!(parse_wav_header(&wav), Some((44, 24000, 1)));
        assert_eq!(parse_wav_header(&[0u8; 64]), None);
    }

    #[tokio::test]
    async fn speak_cancellable_exits_immediately_when_cancelled() {
        let cfg = TtsConfig {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            ..Default::default()
        };
        let client = PokkaTTSClient::new(cfg).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let res = client.speak_cancellable("hello", None, Some(cancel)).await;
        assert!(res.is_ok());
    }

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
