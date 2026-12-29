//! Zero-dependency OpenAI Realtime WebSocket client for `LFM3-Omni-2B`
//! (`ws://<host>:<port>/v1/realtime?model=lfm3-omni-2b`).
//!
//! Verified live against `http://192.168.4.157:8081`:
//! - Handshake returns `101 Switching Protocols` + `session.created`
//! - Input audio format: `audio/pcm` at `16000 Hz`
//! - Output audio format: `audio/pcm` at `24000 Hz`
//! - Supports streaming text, image/video frames (~2 FPS), and audio turns over one persistent socket.

use crate::actuation::browser_cdp::encode_ws_client_text_frame;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LfmRealtimeEvent {
    SessionCreated { session_id: String, model: String },
    TextDelta(String),
    AudioDeltaBase64(String),
    TranscriptDelta(String),
    ResponseDone,
    Error(String),
    Other(String),
}

/// Convert an HTTP OpenAI base URL (e.g. `http://192.168.4.157:8081/v1`) into the
/// corresponding `LFM3-Omni-2B` realtime WebSocket URL.
pub fn build_realtime_ws_url(http_base_url: &str, model: &str) -> Result<String> {
    let mut parsed = Url::parse(http_base_url.trim().trim_end_matches('/'))
        .with_context(|| format!("Invalid LFM base_url: {http_base_url}"))?;
    let scheme = match parsed.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    parsed
        .set_scheme(scheme)
        .map_err(|_| anyhow::anyhow!("Failed setting WebSocket scheme"))?;
    let path = parsed.path().trim_end_matches('/');
    let ws_path = if path.ends_with("/realtime") {
        path.to_string()
    } else if path.ends_with("/v1") {
        format!("{path}/realtime")
    } else {
        format!("{path}/v1/realtime")
    };
    parsed.set_path(&ws_path);
    let model_enc = url::form_urlencoded::byte_serialize(model.as_bytes()).collect::<String>();
    parsed.set_query(Some(&format!("model={model_enc}")));
    Ok(parsed.to_string())
}

/// Build a `session.update` payload configuring `LFM3-Omni-2B` instructions and modalities.
pub fn build_session_update_event(instructions: &str) -> Value {
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "instructions": instructions,
            "output_modalities": ["text", "audio"]
        }
    })
}

/// Build an `input_audio_buffer.append` event carrying raw 16 kHz mono s16le PCM bytes.
pub fn build_audio_append_event(pcm16_bytes: &[u8]) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(pcm16_bytes);
    json!({
        "type": "input_audio_buffer.append",
        "audio": b64
    })
}

/// Build a `conversation.item.create` event attaching a live screen JPEG frame for ~2 FPS video context.
pub fn build_video_frame_event(jpeg_b64: &str) -> Value {
    let uri = if jpeg_b64.starts_with("data:") {
        jpeg_b64.to_string()
    } else {
        format!("data:image/jpeg;base64,{jpeg_b64}")
    };
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "message",
            "role": "user",
            "content": [
                {
                    "type": "input_image",
                    "image_url": uri
                }
            ]
        }
    })
}

/// Build a `conversation.item.create` text message event followed by `response.create`.
pub fn build_text_turn_events(text: &str) -> [Value; 2] {
    [
        json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }
        }),
        json!({
            "type": "response.create"
        }),
    ]
}

/// Parse an incoming OpenAI Realtime JSON frame from `LFM3-Omni-2B`.
pub fn parse_realtime_event(raw: &str) -> Result<LfmRealtimeEvent> {
    let v: Value = serde_json::from_str(raw).context("Invalid LFM realtime JSON event")?;
    let kind = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
    Ok(match kind {
        "session.created" => LfmRealtimeEvent::SessionCreated {
            session_id: v
                .pointer("/session/id")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            model: v
                .pointer("/session/model")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
        },
        "response.output_text.delta" | "response.text.delta" => LfmRealtimeEvent::TextDelta(
            v.get("delta")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        "response.output_audio.delta" | "response.audio.delta" => {
            LfmRealtimeEvent::AudioDeltaBase64(
                v.get("delta")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
            )
        }
        "response.output_audio_transcript.delta"
        | "response.audio_transcript.delta"
        | "conversation.item.input_audio_transcription.completed" => {
            LfmRealtimeEvent::TranscriptDelta(
                v.get("delta")
                    .or_else(|| v.get("transcript"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string(),
            )
        }
        "response.done" => LfmRealtimeEvent::ResponseDone,
        "error" => LfmRealtimeEvent::Error(
            v.pointer("/error/message")
                .and_then(|s| s.as_str())
                .unwrap_or(raw)
                .to_string(),
        ),
        other => LfmRealtimeEvent::Other(other.to_string()),
    })
}

pub struct LfmRealtimeSession {
    stream: TcpStream,
    seq: u32,
}

impl LfmRealtimeSession {
    /// Open a persistent WebSocket session to `LFM3-Omni-2B` `/v1/realtime`.
    pub async fn connect(http_base_url: &str, model: &str) -> Result<Self> {
        let ws_url = build_realtime_ws_url(http_base_url, model)?;
        let parsed = Url::parse(&ws_url)?;
        let host = parsed.host_str().context("Realtime URL missing host")?;
        let port = parsed.port().unwrap_or(80);
        let path = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };

        let mut stream = tokio::time::timeout(
            Duration::from_secs(3),
            TcpStream::connect((host, port)),
        )
        .await
        .context("LFM realtime connect timed out")?
        .context("LFM realtime connect failed")?;
        let _ = stream.set_nodelay(true);

        let key = base64::engine::general_purpose::STANDARD.encode(uuid::Uuid::new_v4().as_bytes());
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;

        let mut resp_buf = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while !resp_buf.ends_with(b"\r\n\r\n") && resp_buf.len() < 4096 {
            stream.read_exact(&mut byte).await?;
            resp_buf.push(byte[0]);
        }
        let header_str = String::from_utf8_lossy(&resp_buf);
        if !header_str.contains("101") {
            bail!("LFM realtime WebSocket upgrade failed: {header_str}");
        }

        Ok(Self { stream, seq: 1 })
    }

    fn next_mask(&mut self) -> [u8; 4] {
        self.seq = self.seq.wrapping_add(0x9E37_79B9);
        self.seq.to_be_bytes()
    }

    pub async fn send_event(&mut self, event: &Value) -> Result<()> {
        let mask = self.next_mask();
        let frame = encode_ws_client_text_frame(event.to_string().as_bytes(), mask);
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    pub async fn send_video_frame(&mut self, jpeg_b64: &str) -> Result<()> {
        self.send_event(&build_video_frame_event(jpeg_b64)).await
    }

    pub async fn append_audio_pcm16(&mut self, pcm16_bytes: &[u8]) -> Result<()> {
        self.send_event(&build_audio_append_event(pcm16_bytes)).await
    }

    pub async fn send_text_turn(&mut self, text: &str) -> Result<()> {
        for ev in build_text_turn_events(text) {
            self.send_event(&ev).await?;
        }
        Ok(())
    }

    pub async fn next_event(&mut self) -> Result<LfmRealtimeEvent> {
        loop {
            let mut hdr = [0u8; 2];
            self.stream.read_exact(&mut hdr).await?;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7F) as u64;
            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream.read_exact(&mut ext).await?;
                len = u16::from_be_bytes(ext) as u64;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream.read_exact(&mut ext).await?;
                len = u64::from_be_bytes(ext);
            }
            let mut mask = [0u8; 4];
            if masked {
                self.stream.read_exact(&mut mask).await?;
            }
            let mut payload = vec![0u8; len as usize];
            self.stream.read_exact(&mut payload).await?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            match opcode {
                0x01 => {
                    let txt = String::from_utf8_lossy(&payload);
                    return parse_realtime_event(&txt);
                }
                0x08 => bail!("LFM realtime WebSocket closed"),
                0x09 => {
                    // Pong reply to keep persistent video/audio stream alive
                    let mut pong = vec![0x8A, 0x80];
                    pong.extend_from_slice(&self.next_mask());
                    let _ = self.stream.write_all(&pong).await;
                }
                _ => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_realtime_ws_url_from_http_base() {
        assert_eq!(
            build_realtime_ws_url("http://192.168.4.157:8081/v1", "lfm3-omni-2b").unwrap(),
            "ws://192.168.4.157:8081/v1/realtime?model=lfm3-omni-2b"
        );
        assert_eq!(
            build_realtime_ws_url("http://192.168.4.157:8081", "lfm3-omni-2b").unwrap(),
            "ws://192.168.4.157:8081/v1/realtime?model=lfm3-omni-2b"
        );
    }

    #[test]
    fn parses_live_session_created_and_stream_deltas() {
        let created = r#"{"type":"session.created","session":{"id":"sess_abc","model":"lfm3-omni-2b"}}"#;
        assert_eq!(
            parse_realtime_event(created).unwrap(),
            LfmRealtimeEvent::SessionCreated {
                session_id: "sess_abc".to_string(),
                model: "lfm3-omni-2b".to_string()
            }
        );
        assert_eq!(
            parse_realtime_event(r#"{"type":"response.output_text.delta","delta":"Clicking"}"#)
                .unwrap(),
            LfmRealtimeEvent::TextDelta("Clicking".to_string())
        );
        assert_eq!(
            parse_realtime_event(r#"{"type":"response.done"}"#).unwrap(),
            LfmRealtimeEvent::ResponseDone
        );
    }

    #[test]
    fn builds_video_audio_and_text_events() {
        let vf = build_video_frame_event("AAAA");
        assert_eq!(vf["type"], "conversation.item.create");
        assert_eq!(
            vf["item"]["content"][0]["image_url"],
            "data:image/jpeg;base64,AAAA"
        );
        let au = build_audio_append_event(&[0, 1, 2, 3]);
        assert_eq!(au["type"], "input_audio_buffer.append");
        let turn = build_text_turn_events("Click the first video");
        assert_eq!(turn[0]["type"], "conversation.item.create");
        assert_eq!(turn[1]["type"], "response.create");
    }
}
