//! Zero-dependency-bloat async HTTP/1.1 + SSE server for Sky Crash Mission Control (`sky-crash ui`).

use crate::actuation::ydotool::YdotoolDriver;
use crate::audio::asr::CohereASRClient;
use crate::audio::tts::PokkaTTSClient;
use crate::audio::voice_loop::VoiceController;
use crate::compositor::create_compositor_adapter;
use crate::config::SkyCrashConfig;
use crate::models::d1_client::D1OmniClient;
use crate::models::qwen4_client::Qwen4Client;
use crate::orchestrator::fsm::{LiveDesktopBackend, Orchestrator, RunOptions};
use crate::perception::atspi::AtsPiExtractor;
use crate::safety::confirm::{ConfirmationGate, VoiceConfirmHook};
use crate::safety::killswitch::KillSwitch;
use crate::telemetry::TraceLogger;
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot, Mutex};

const INDEX_HTML: &str = include_str!("index.html");

#[derive(Clone)]
struct UiState {
    cfg: SkyCrashConfig,
    events_tx: broadcast::Sender<String>,
    pending_confirm: Arc<Mutex<Option<oneshot::Sender<(bool, bool)>>>>,
}

struct WebConfirmHook {
    events_tx: broadcast::Sender<String>,
    pending_confirm: Arc<Mutex<Option<oneshot::Sender<(bool, bool)>>>>,
}

#[async_trait]
impl VoiceConfirmHook for WebConfirmHook {
    async fn confirm_voice(&self, action_summary: &str) -> Result<(bool, bool)> {
        let (tx, rx) = oneshot::channel();
        *self.pending_confirm.lock().await = Some(tx);
        let ev = json!({
            "type": "confirm_request",
            "action_summary": action_summary,
            "reason": "High-risk action requires approval in Mission Control"
        });
        let _ = self.events_tx.send(ev.to_string());
        match tokio::time::timeout(std::time::Duration::from_secs(60), rx).await {
            Ok(Ok(pair)) => Ok(pair),
            _ => Ok((false, false)),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RunRequest {
    goal: String,
    #[serde(default)]
    plan_first: bool,
    #[serde(default)]
    vision: bool,
    #[serde(default)]
    voice: bool,
    #[serde(default)]
    allow_destructive: bool,
}

#[derive(Debug, Deserialize)]
struct ConfirmRequest {
    approved: bool,
    #[serde(default)]
    abort_run: bool,
}

#[derive(Debug, Deserialize)]
struct TtsTestRequest {
    text: String,
    voice: Option<String>,
}

pub async fn serve_ui(cfg: SkyCrashConfig, host: &str, port: u16) -> Result<()> {
    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind Sky Crash UI on {addr}"))?;

    let (events_tx, _) = broadcast::channel(128);
    let state = UiState {
        cfg,
        events_tx,
        pending_confirm: Arc::new(Mutex::new(None)),
    };

    println!("Sky Crash Mission Control UI running at http://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, st).await;
        });
    }
}

async fn handle_connection(mut stream: TcpStream, state: UiState) -> Result<()> {
    let mut buf = vec![0u8; 65536];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req_str.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");
    let body = req_str
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("");

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            send_response(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes()).await?;
        }
        ("GET", "/api/events") => {
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
            stream.write_all(header.as_bytes()).await?;
            let mut rx = state.events_tx.subscribe();
            while let Ok(payload) = rx.recv().await {
                let frame = format!("data: {payload}\n\n");
                if stream.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
            }
        }
        ("GET", "/api/health") => {
            let d1 = D1OmniClient::new(state.cfg.models.d1_omni.clone())?;
            let qwen4 = Qwen4Client::new(state.cfg.models.qwen4.clone())?;
            let asr = CohereASRClient::new(state.cfg.audio.asr.clone())?;
            let tts = PokkaTTSClient::new(state.cfg.audio.tts.clone())?;
            let (d1_ok, q_ok, asr_ok, tts_ok) =
                tokio::join!(d1.health(), qwen4.health(), asr.health(), tts.health());
            let ydo_ok = state.cfg.actuation.resolved_ydotool_socket().exists();
            let resp = json!({
                "d1_omni": d1_ok,
                "qwen4": q_ok,
                "asr": asr_ok,
                "tts": tts_ok,
                "ydotoold": ydo_ok
            });
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("GET", "/api/dump-ui") => {
            let resp = match create_compositor_adapter(&state.cfg) {
                Ok(comp) => match comp.get_active_window().await {
                    Ok(win) => {
                        let ext = AtsPiExtractor::new(state.cfg.perception.clone());
                        let snap = ext.capture_snapshot(&win, "ui0").await;
                        serde_json::to_value(snap).unwrap_or_else(|e| json!({"error": e.to_string()}))
                    }
                    Err(e) => json!({"error": e.to_string()}),
                },
                Err(e) => json!({"error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("GET", "/api/voices") => {
            let resp = match PokkaTTSClient::new(state.cfg.audio.tts.clone()) {
                Ok(tts) => tts
                    .list_voices()
                    .await
                    .unwrap_or_else(|e| json!({"error": e.to_string()})),
                Err(e) => json!({"error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/tts/test") => {
            let parsed: TtsTestRequest = serde_json::from_str(body).unwrap_or(TtsTestRequest {
                text: "Sky Crash online.".to_string(),
                voice: None,
            });
            let resp = match PokkaTTSClient::new(state.cfg.audio.tts.clone()) {
                Ok(tts) => match tts.speak(&parsed.text, parsed.voice.as_deref()).await {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/voice/listen") => {
            let resp = match (
                CohereASRClient::new(state.cfg.audio.asr.clone()),
                PokkaTTSClient::new(state.cfg.audio.tts.clone()),
                D1OmniClient::new(state.cfg.models.d1_omni.clone()),
            ) {
                (Ok(asr), Ok(tts), Ok(d1)) => {
                    let vc = VoiceController::new(
                        asr,
                        tts,
                        d1,
                        state.cfg.audio.asr.clone(),
                        state.cfg.audio.tts.clone(),
                    );
                    match vc.listen_for_goal().await {
                        Ok(Some(t)) => json!({"transcript": t}),
                        Ok(None) => json!({"transcript": ""}),
                        Err(e) => json!({"error": e.to_string()}),
                    }
                }
                _ => json!({"error": "Failed to initialize voice clients"}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/stop") => {
            let _ = KillSwitch::trigger_stop_sentinel(None);
            send_json(&mut stream, "200 OK", &json!({"ok": true})).await?;
        }
        ("POST", "/api/confirm") => {
            if let Ok(req) = serde_json::from_str::<ConfirmRequest>(body) {
                if let Some(tx) = state.pending_confirm.lock().await.take() {
                    let _ = tx.send((req.approved, req.abort_run));
                }
            }
            send_json(&mut stream, "200 OK", &json!({"ok": true})).await?;
        }
        ("POST", "/api/run") => {
            let req: RunRequest = match serde_json::from_str(body) {
                Ok(r) => r,
                Err(e) => {
                    send_json(&mut stream, "400 Bad Request", &json!({"error": e.to_string()})).await?;
                    return Ok(());
                }
            };
            let st = state.clone();
            tokio::spawn(async move {
                run_goal_for_ui(st, req).await;
            });
            send_json(&mut stream, "202 Accepted", &json!({"started": true})).await?;
        }
        _ => {
            send_json(&mut stream, "404 Not Found", &json!({"error": "not found"})).await?;
        }
    }
    Ok(())
}

async fn run_goal_for_ui(state: UiState, req: RunRequest) {
    let _ = KillSwitch::clear_stop_sentinel(None);
    let ks = Arc::new(KillSwitch::new());
    let comp = match create_compositor_adapter(&state.cfg) {
        Ok(c) => c,
        Err(e) => {
            let _ = state.events_tx.send(
                json!({"type": "run_finished", "status": "Failed", "summary": e.to_string(), "d1_steps": 0, "qwen4_fast_steps": 0, "qwen4_smart_steps": 0}).to_string()
            );
            return;
        }
    };
    let extractor = AtsPiExtractor::new(state.cfg.perception.clone());
    let driver = YdotoolDriver::new(state.cfg.actuation.clone(), Arc::clone(&ks));
    let desktop = Arc::new(LiveDesktopBackend::new(
        comp,
        extractor,
        driver,
        Arc::clone(&ks),
        state.cfg.clone(),
    ));
    let Ok(d1) = D1OmniClient::new(state.cfg.models.d1_omni.clone()) else { return };
    let Ok(qwen4) = Qwen4Client::new(state.cfg.models.qwen4.clone()) else { return };

    let mut sec = state.cfg.security.clone();
    sec.confirm_backend = "voice".to_string(); // routes through our WebConfirmHook
    let hook: Arc<dyn VoiceConfirmHook> = Arc::new(WebConfirmHook {
        events_tx: state.events_tx.clone(),
        pending_confirm: state.pending_confirm.clone(),
    });
    let confirm_gate = ConfirmationGate::new(sec, Some(hook));
    let logger = TraceLogger::new(&state.cfg.general.trace_dir).ok();

    let mut orch = Orchestrator::new(
        state.cfg.clone(),
        desktop,
        Arc::new(d1),
        Arc::new(qwen4),
        confirm_gate,
        ks,
        logger,
    );

    match orch
        .run(
            &req.goal,
            RunOptions {
                plan_first: req.plan_first,
                force_vision: req.vision,
                allow_destructive: req.allow_destructive,
            },
        )
        .await
    {
        Ok(res) => {
            let _ = state.events_tx.send(
                json!({
                    "type": "run_finished",
                    "status": format!("{:?}", res.status),
                    "summary": res.summary,
                    "steps": res.steps,
                    "d1_steps": res.d1_steps,
                    "qwen4_fast_steps": res.qwen4_fast_steps,
                    "qwen4_smart_steps": res.qwen4_smart_steps
                })
                .to_string(),
            );
            if req.voice {
                if let Ok(tts) = PokkaTTSClient::new(state.cfg.audio.tts.clone()) {
                    let _ = tts.speak(&res.summary, None).await;
                }
            }
        }
        Err(e) => {
            let _ = state.events_tx.send(
                json!({
                    "type": "run_finished",
                    "status": "Failed",
                    "summary": e.to_string(),
                    "d1_steps": 0,
                    "qwen4_fast_steps": 0,
                    "qwen4_smart_steps": 0
                })
                .to_string(),
            );
        }
    }
}

async fn send_json(stream: &mut TcpStream, status: &str, v: &Value) -> Result<()> {
    let body = serde_json::to_vec(v)?;
    send_response(stream, status, "application/json", &body).await
}

async fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_ui_html_is_present() {
        assert!(INDEX_HTML.contains("Sky Crash"));
        assert!(INDEX_HTML.contains("/api/events"));
        assert!(INDEX_HTML.contains("Pokka 1.0 Voice Studio"));
    }
}
