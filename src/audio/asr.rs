//! Cohere Transcribe 2.0 ASR client (`http://192.168.4.137:8010/v1`) and PipeWire raw-PCM VAD capture.

use crate::config::AsrConfig;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use reqwest::multipart::{Form, Part};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Compute RMS amplitude of little-endian signed 16-bit PCM audio bytes.
pub fn compute_rms_pcm16(chunk: &[u8]) -> f64 {
    let sample_count = chunk.len() / 2;
    if sample_count == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for pair in chunk.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as f64;
        sum_sq += s * s;
    }
    (sum_sq / sample_count as f64).sqrt()
}

/// Wrap raw 16-bit mono PCM samples into a standard 44-byte RIFF/WAVE container.
pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let file_len = 36u32.saturating_add(data_len);
    let byte_rate = sample_rate * 2;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&file_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

#[derive(Debug, Clone)]
pub struct CohereASRClient {
    http: reqwest::Client,
    cfg: AsrConfig,
}

impl CohereASRClient {
    pub fn new(cfg: AsrConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs_f64(cfg.timeout_s.max(2.0)))
            .tcp_nodelay(true)
            .build()
            .context("Failed to build reqwest client for Cohere ASR")?;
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

    pub async fn transcribe_wav(&self, wav_bytes: &[u8], filename: &str) -> Result<String> {
        let primary_url = format!("{}/audio/transcriptions", self.base_v1());
        let file_part = Part::bytes(wav_bytes.to_vec())
            .file_name(filename.to_string())
            .mime_str("audio/wav")?;
        let form = Form::new()
            .text("model", self.cfg.model.clone())
            .text("response_format", "json")
            .part("file", file_part);

        let mut primary_err = None;
        match self.http.post(&primary_url).multipart(form).send().await {
            Ok(resp) if resp.status().is_success() => {
                let v: Value = resp.json().await.context("Invalid ASR JSON response")?;
                if let Some(text) = v
                    .get("text")
                    .or_else(|| v.get("transcript"))
                    .and_then(|s| s.as_str())
                {
                    return Ok(text.trim().to_string());
                }
            }
            Ok(resp) => {
                let code = resp.status();
                let body = resp.text().await.unwrap_or_default();
                primary_err = Some(format!("{primary_url} -> {code}: {body}"));
            }
            Err(e) => {
                primary_err = Some(format!("{primary_url} -> {e}"));
            }
        }

        // Fallback to POST /transcribe with JSON {audio_b64}
        let fallback_url = format!("{}/transcribe", self.base_root());
        let b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
        let resp = self
            .http
            .post(&fallback_url)
            .json(&json!({ "audio_b64": b64 }))
            .send()
            .await
            .with_context(|| {
                format!(
                    "Cohere ASR failed (primary: {:?}, fallback: {fallback_url})",
                    primary_err
                )
            })?;
        if !resp.status().is_success() {
            let code = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!(
                "Cohere ASR failed ({code}): {text} (primary: {:?})",
                primary_err
            );
        }
        let v: Value = resp
            .json()
            .await
            .context("Invalid ASR fallback JSON response")?;
        let text = v
            .get("text")
            .or_else(|| v.get("transcript"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        Ok(text)
    }
}

fn spawn_raw_mic_recorder(sample_rate: u32) -> Result<(tokio::process::Child, &'static str)> {
    let rate = sample_rate.to_string();
    // 1. PipeWire native (`pw-record --raw` is MANDATORY; without `--raw`, stdout is big-endian `.au`!)
    if let Ok(c) = Command::new("pw-record")
        .args(["--raw", "--rate", &rate, "--channels", "1", "--format", "s16", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        return Ok((c, "pw-record"));
    }
    // 2. PipeWire PulseAudio compatibility (`parec`)
    if let Ok(c) = Command::new("parec")
        .args([
            "--raw",
            &format!("--rate={rate}"),
            "--channels=1",
            "--format=s16le",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        return Ok((c, "parec"));
    }
    // 3. ALSA fallback (`arecord`)
    let c = Command::new("arecord")
        .args(["-q", "-f", "S16_LE", "-r", &rate, "-c", "1", "-t", "raw", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("No microphone recorder found (need pw-record, parec, or arecord)")?;
    Ok((c, "arecord"))
}

/// Record a single utterance from PipeWire (`pw-record --raw`), `parec`, or `arecord` using
/// adaptive-floor RMS VAD + 300ms pre-roll buffer + optional manual stop & live RMS callbacks.
pub async fn record_utterance_wav(cfg: &AsrConfig, max_override_s: Option<f64>) -> Result<Vec<u8>> {
    record_utterance_wav_with_hooks(cfg, max_override_s, None, None).await
}

pub async fn record_utterance_wav_with_hooks(
    cfg: &AsrConfig,
    max_override_s: Option<f64>,
    stop_signal: Option<Arc<AtomicBool>>,
    mut on_level: Option<Box<dyn FnMut(f64, bool) + Send>>,
) -> Result<Vec<u8>> {
    let (mut child, rec_name) = spawn_raw_mic_recorder(cfg.sample_rate)?;
    let mut stdout = child
        .stdout
        .take()
        .context("Failed to open audio recorder stdout")?;
    let stderr_pipe = child.stderr.take();

    let max_s = max_override_s.unwrap_or(cfg.max_utterance_s).min(25.0);
    let silence_ms = cfg.silence_end_ms.clamp(450, 2000);
    let max_wait_for_speech_s = max_s.min(8.0);
    let started = Instant::now();
    let mut speech_started = false;
    let mut last_voice = Instant::now();
    let mut pcm = Vec::new();
    let mut pre_roll: VecDeque<Vec<u8>> = VecDeque::with_capacity(8);
    let mut all_captured = Vec::new();
    let mut buf = [0u8; 1600]; // 50ms at 16kHz s16 mono

    // Adaptive ambient noise calibration over first 4 frames (~200ms)
    let mut cal_frames = 0u32;
    let mut cal_sum = 0.0f64;
    let mut dynamic_threshold = cfg.vad_rms_threshold.clamp(120.0, 380.0);
    let mut total_bytes_read = 0usize;
    let mut last_level_emit = Instant::now();
    let mut manually_stopped = false;

    loop {
        if let Some(ref flag) = stop_signal {
            if flag.load(Ordering::Relaxed) {
                manually_stopped = true;
                break;
            }
        }
        let elapsed = started.elapsed().as_secs_f64();
        if elapsed >= max_s {
            break;
        }
        if !speech_started && elapsed >= max_wait_for_speech_s {
            break;
        }

        let n = match tokio::time::timeout(Duration::from_millis(250), stdout.read(&mut buf)).await
        {
            Ok(Ok(n)) => n,
            Ok(Err(_)) => 0,
            Err(_) => continue,
        };
        if n == 0 {
            break;
        }
        total_bytes_read += n;
        let chunk = &buf[..n];
        let rms = compute_rms_pcm16(chunk);

        if cal_frames < 4 {
            cal_frames += 1;
            cal_sum += rms;
            if cal_frames == 4 {
                let ambient = cal_sum / 4.0;
                // Trigger cleanly above ambient noise, capped so quiet mics still work!
                let adaptive = (ambient * 2.4 + 45.0).clamp(110.0, 420.0);
                dynamic_threshold = adaptive.min(cfg.vad_rms_threshold.max(160.0));
            }
        }

        if rms >= dynamic_threshold {
            if !speech_started {
                speech_started = true;
                for prev in pre_roll.drain(..) {
                    pcm.extend_from_slice(&prev);
                }
            }
            last_voice = Instant::now();
        }

        if speech_started {
            pcm.extend_from_slice(chunk);
            if last_voice.elapsed().as_millis() as u64 >= silence_ms && pcm.len() >= 6400 {
                break;
            }
        } else {
            if pre_roll.len() >= 6 {
                pre_roll.pop_front();
            }
            pre_roll.push_back(chunk.to_vec());
            // Keep rolling backup in case user clicks Mic again to stop manually with quiet voice
            if all_captured.len() < 16000 * 2 * 10 {
                all_captured.extend_from_slice(chunk);
            }
        }

        if let Some(ref mut cb) = on_level {
            if last_level_emit.elapsed() >= Duration::from_millis(55) {
                last_level_emit = Instant::now();
                cb(rms, speech_started);
            }
        }
    }

    let _ = child.kill().await;
    let _ = child.wait().await;

    if total_bytes_read == 0 {
        let mut err_txt = String::new();
        if let Some(mut se) = stderr_pipe {
            let _ = tokio::time::timeout(Duration::from_millis(120), se.read_to_string(&mut err_txt))
                .await;
        }
        let detail = err_txt.trim();
        if detail.is_empty() {
            bail!("{rec_name} produced 0 bytes — check default microphone in PipeWire (wpctl status)");
        } else {
            bail!("{rec_name} failed: {detail}");
        }
    }

    // If user clicked Mic again to stop manually and spoke softly below threshold, still transcribe!
    if pcm.is_empty() && manually_stopped && all_captured.len() >= 6400 {
        pcm = all_captured;
    }

    Ok(pcm16_to_wav(&pcm, cfg.sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn rms_and_wav_header_are_valid() {
        let mut pcm = Vec::new();
        for _ in 0..160 {
            pcm.extend_from_slice(&1000i16.to_le_bytes());
        }
        assert!((compute_rms_pcm16(&pcm) - 1000.0).abs() < 1e-6);
        let wav = pcm16_to_wav(&pcm, 16000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + pcm.len());
    }

    #[tokio::test]
    async fn asr_falls_back_to_transcribe_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if req.starts_with("POST /v1/audio/transcriptions") {
                    ("500 Internal Server Error", r#"{"error":"busy"}"#)
                } else {
                    ("200 OK", r#"{"text":"open firefox"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = AsrConfig {
            base_url: format!("http://{addr}/v1"),
            ..Default::default()
        };
        let client = CohereASRClient::new(cfg).unwrap();
        let wav = pcm16_to_wav(&[0u8; 32], 16000);
        let transcript = client.transcribe_wav(&wav, "test.wav").await.unwrap();
        assert_eq!(transcript, "open firefox");
    }
}
