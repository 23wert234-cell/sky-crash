//! Embedded real-time Mission Control Studio server (`sky-crash ui`).
//!
//! Auto-launches as a frameless desktop app window (`--app=...` on Chromium/Brave/Chrome/Edge/Vivaldi,
//! falling back to `xdg-open`), and provides live endpoints for:
//! - `GET/POST /api/config` (live edit & save to `config.toml` with instant hot-reload)
//! - `GET /api/health` (parallel service health + latency checks)
//! - `GET /api/dump-ui` & `POST /api/vision-capture` (AT-SPI2 + grim/spectacle preview)
//! - `POST /api/run`, `POST /api/stop`, `POST /api/confirm`, `GET /api/events` (SSE)
//! - `GET /api/voices`, `POST /api/tts/test`, `POST /api/voices/clone`, `POST /api/voice/listen`
//! - `POST /api/calibrate` & `GET /api/runs`

use crate::actuation::ydotool::YdotoolDriver;
use crate::audio::asr::CohereASRClient;
use crate::audio::tts::PokkaTTSClient;
use crate::audio::voice_loop::VoiceController;
use crate::compositor::create_compositor_adapter;
use crate::config::{expand_tilde, SkyCrashConfig};
use crate::models::d1_client::D1OmniClient;
use crate::models::qwen4_client::Qwen4Client;
use crate::orchestrator::fsm::{LiveDesktopBackend, Orchestrator, RunOptions};
use crate::perception::atspi::AtsPiExtractor;
use crate::perception::vision::capture_window_vision;
use crate::safety::confirm::{ConfirmationGate, VoiceConfirmHook};
use crate::safety::killswitch::KillSwitch;
use crate::telemetry::TraceLogger;
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{broadcast, oneshot, Mutex, RwLock};

const INDEX_HTML: &str = include_str!("index.html");
const HUD_HTML: &str = include_str!("hud.html");

const HUD_WIDTH: i32 = 580;
const HUD_HEIGHT_COMPACT: i32 = 76;
const HUD_HEIGHT_EXPANDED: i32 = 490;
const HUD_TOP_MARGIN: i32 = 14;

#[derive(Clone)]
struct UiState {
    cfg: Arc<RwLock<SkyCrashConfig>>,
    config_path: PathBuf,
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

#[derive(Debug, Deserialize)]
struct CloneVoiceRequest {
    name: String,
    clip_path: String,
}

#[derive(Debug, Deserialize)]
struct HudResizeRequest {
    expanded: bool,
}

/// Apply compositor-native always-on-top, pinned, borderless top-center placement for `Sky Crash HUD`.
pub async fn configure_hud_overlay(expanded: bool, wait_for_map: bool) {
    let h = if expanded {
        HUD_HEIGHT_EXPANDED
    } else {
        HUD_HEIGHT_COMPACT
    };

    // Hyprland: register runtime windowrulev2 rules + post-map dispatch by exact window address
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        let selectors = [
            "class:^(sky-crash-hud)$",
            "title:^(Sky Crash HUD)$",
        ];
        for sel in selectors {
            let rules = [
                format!("float, {sel}"),
                format!("pin, {sel}"),
                format!("noborder, {sel}"),
                format!("size {HUD_WIDTH} {h}, {sel}"),
            ];
            for r in rules {
                let _ = Command::new("hyprctl")
                    .args(["keyword", "windowrulev2", &r])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
        }

        // Poll hyprctl -j clients to find the exact HUD window address and enforce float+pin+top-center
        let attempts = if wait_for_map { 20 } else { 1 };
        for _ in 0..attempts {
            if enforce_hyprland_hud_by_address(h).await {
                break;
            }
            if wait_for_map {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
        }
        return;
    }

    // KDE Plasma 6: KWin Scripting D-Bus (keepAbove + onAllDesktops + noBorder + top-center)
    let xdg = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    if xdg.contains("kde") || std::env::var("KDE_FULL_SESSION").as_deref() == Ok("true") {
        let js = format!(
            r#"(function () {{
    var list = workspace.windowList();
    for (var i = 0; i < list.length; i++) {{
        var w = list[i];
        if (String(w.caption || "").indexOf("Sky Crash HUD") !== -1) {{
            w.keepAbove = true;
            w.onAllDesktops = true;
            w.noBorder = true;
            var out = w.output ? w.output.geometry : {{ x: 0, y: 0, width: 1920, height: 1080 }};
            var gx = Math.round(out.x + (out.width - {HUD_WIDTH}) / 2);
            w.frameGeometry = {{ x: gx, y: out.y + {HUD_TOP_MARGIN}, width: {HUD_WIDTH}, height: {h} }};
            break;
        }}
    }}
}})();"#
        );
        let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
        let path = PathBuf::from(dir).join("skycrash_kwin_hud.js");
        if tokio::fs::write(&path, js).await.is_ok() {
            if let Ok(conn) = zbus::Connection::session().await {
                if let Ok(scripting) = zbus::Proxy::new(
                    &conn,
                    "org.kde.KWin",
                    "/Scripting",
                    "org.kde.kwin.Scripting",
                )
                .await
                {
                    let p_str = path.to_string_lossy().to_string();
                    if let Ok(id) = scripting
                        .call::<_, _, i32>("loadScript", &(p_str.as_str(), "skycrash_hud"))
                        .await
                    {
                        let obj = format!("/Scripting/Script{id}");
                        if let Ok(sp) = zbus::Proxy::new(
                            &conn,
                            "org.kde.KWin",
                            obj.as_str(),
                            "org.kde.kwin.Script",
                        )
                        .await
                        {
                            let _: Result<(), _> = sp.call("run", &()).await;
                        }
                        let _: Result<bool, _> =
                            scripting.call("unloadScript", &("skycrash_hud",)).await;
                    }
                }
            }
        }
    }
}

async fn enforce_hyprland_hud_by_address(height: i32) -> bool {
    let Ok(out) = Command::new("hyprctl").args(["-j", "clients"]).output().await else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let Ok(clients) = serde_json::from_slice::<Vec<Value>>(&out.stdout) else {
        return false;
    };
    let found = clients.iter().find(|c| {
        let cls = c.get("class").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
        let init_cls = c.get("initialClass").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
        let title = c.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let init_title = c.get("initialTitle").and_then(|v| v.as_str()).unwrap_or("");
        cls == "sky-crash-hud"
            || init_cls == "sky-crash-hud"
            || title.contains("Sky Crash HUD")
            || init_title.contains("/hud")
    });
    let Some(win) = found else {
        return false;
    };
    let Some(addr) = win.get("address").and_then(|v| v.as_str()) else {
        return false;
    };
    let is_floating = win.get("floating").and_then(|v| v.as_bool()).unwrap_or(false);
    let is_pinned = win.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
    let mon_id = win.get("monitor").and_then(|v| v.as_i64());

    // Compute exact top-center X from active monitor logical width
    let mut target_x = (1920 - HUD_WIDTH) / 2;
    let mut target_y = HUD_TOP_MARGIN;
    if let Ok(m_out) = Command::new("hyprctl").args(["-j", "monitors"]).output().await {
        if let Ok(mons) = serde_json::from_slice::<Vec<Value>>(&m_out.stdout) {
            let mon = mon_id
                .and_then(|id| mons.iter().find(|m| m.get("id").and_then(|v| v.as_i64()) == Some(id)))
                .or_else(|| mons.iter().find(|m| m.get("focused").and_then(|v| v.as_bool()) == Some(true)))
                .or_else(|| mons.first());
            if let Some(m) = mon {
                let scale = m.get("scale").and_then(|v| v.as_f64()).filter(|s| *s > 0.0).unwrap_or(1.0);
                let mx = m.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let my = m.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let mw = (m.get("width").and_then(|v| v.as_f64()).unwrap_or(1920.0) / scale).round() as i32;
                target_x = mx + (mw - HUD_WIDTH) / 2;
                target_y = my + HUD_TOP_MARGIN;
            }
        }
    }

    let sel = format!("address:{addr}");
    if !is_floating {
        let _ = Command::new("hyprctl").args(["dispatch", "togglefloating", &sel]).status().await;
    }
    if !is_pinned {
        let _ = Command::new("hyprctl").args(["dispatch", "pin", &sel]).status().await;
    }
    let _ = Command::new("hyprctl")
        .args(["dispatch", "resizewindowpixel", &format!("exact {HUD_WIDTH} {height},{sel}")])
        .status()
        .await;
    let _ = Command::new("hyprctl")
        .args(["dispatch", "movewindowpixel", &format!("exact {target_x} {target_y},{sel}")])
        .status()
        .await;
    let _ = Command::new("hyprctl")
        .args(["dispatch", "alterzorder", &format!("top,{sel}")])
        .status()
        .await;
    true
}

/// Launch a frameless native-feeling desktop app window pointing at `url`.
pub async fn launch_app_window(url: &str, width: i32, height: i32, hud_class: bool) {
    let app_arg = format!("--app={url}");
    let size_arg = format!("--window-size={width},{height}");
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let profile_dir = if hud_class {
        format!("{runtime}/sky-crash-hud-profile")
    } else {
        format!("{runtime}/sky-crash-ui-profile")
    };
    let user_data_arg = format!("--user-data-dir={profile_dir}");
    let class_arg = if hud_class {
        "--class=sky-crash-hud"
    } else {
        "--class=sky-crash-ui"
    };

    let candidates = [
        "chromium",
        "google-chrome",
        "brave",
        "brave-browser",
        "vivaldi",
        "microsoft-edge",
    ];
    for bin in candidates {
        if Command::new(bin)
            .args([
                app_arg.as_str(),
                size_arg.as_str(),
                class_arg,
                user_data_arg.as_str(),
                "--no-first-run",
                "--no-default-browser-check",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

pub async fn serve_ui(
    cfg: SkyCrashConfig,
    config_path: Option<PathBuf>,
    host: &str,
    port: u16,
    open_window: bool,
    hud_mode: bool,
) -> Result<()> {
    let addr = format!("{host}:{port}");
    let url = if hud_mode {
        format!("http://{addr}/hud")
    } else {
        format!("http://{addr}")
    };

    // Single-instance check: if Sky Crash server is already running on this port,
    // simply open/focus the HUD or Console window and exit cleanly (ideal for app launcher clicks!).
    if TcpStream::connect(&addr).await.is_ok() {
        if open_window {
            if hud_mode {
                configure_hud_overlay(false, false).await;
                if !enforce_hyprland_hud_by_address(HUD_HEIGHT_COMPACT).await {
                    launch_app_window(&url, HUD_WIDTH, HUD_HEIGHT_COMPACT, true).await;
                    configure_hud_overlay(false, true).await;
                }
            } else {
                launch_app_window(&url, 1360, 880, false).await;
            }
        }
        return Ok(());
    }

    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind Sky Crash UI on {addr}"))?;

    let resolved_cfg_path = config_path.unwrap_or_else(|| {
        let xdg_cfg = crate::config::expand_tilde("~/.config/sky-crash/config.toml");
        if xdg_cfg.is_file() {
            xdg_cfg
        } else {
            PathBuf::from("config.toml")
        }
    });
    let (events_tx, _) = broadcast::channel(256);
    let state = UiState {
        cfg: Arc::new(RwLock::new(cfg)),
        config_path: resolved_cfg_path,
        events_tx,
        pending_confirm: Arc::new(Mutex::new(None)),
    };

    println!(
        "Sky Crash {} running at {url}",
        if hud_mode { "Floating HUD" } else { "Carbon Console" }
    );
    if open_window {
        let u = url.clone();
        tokio::spawn(async move {
            if hud_mode {
                configure_hud_overlay(false, false).await;
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                launch_app_window(&u, HUD_WIDTH, HUD_HEIGHT_COMPACT, true).await;
                // Poll Hyprland/KWin until the new window maps, then lock float+pin+top-center
                configure_hud_overlay(false, true).await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(180)).await;
                launch_app_window(&u, 1360, 880, false).await;
            }
        });
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, st).await;
        });
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Result<(String, String, String)> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let mut header_end = 0usize;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok((String::new(), String::new(), String::new()));
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() > 256 * 1024 {
            break;
        }
    }
    let header_str = String::from_utf8_lossy(&raw[..raw.len().min(header_end)]).to_string();
    let mut lines = header_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    while raw.len() < header_end + content_len && raw.len() < 2 * 1024 * 1024 {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&raw[header_end.min(raw.len())..]).to_string();
    Ok((method, path, body))
}

async fn handle_connection(mut stream: TcpStream, state: UiState) -> Result<()> {
    let (method, path, body) = read_http_request(&mut stream).await?;
    if method.is_empty() {
        return Ok(());
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            send_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
            )
            .await?;
        }
        ("GET", "/hud") => {
            send_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                HUD_HTML.as_bytes(),
            )
            .await?;
        }
        ("POST", "/api/hud/resize") => {
            let expanded = serde_json::from_str::<HudResizeRequest>(&body)
                .map(|r| r.expanded)
                .unwrap_or(false);
            configure_hud_overlay(expanded, false).await;
            send_json(&mut stream, "200 OK", &json!({"ok": true, "expanded": expanded})).await?;
        }
        ("GET", "/api/update/status") => {
            let resp = match crate::updater::check_for_updates().await {
                Ok(st) => serde_json::to_value(st).unwrap_or_else(|e| json!({"error": e.to_string()})),
                Err(e) => json!({"error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/update") => {
            let resp = match crate::updater::perform_self_update().await {
                Ok(res) => serde_json::to_value(res).unwrap_or_else(|e| json!({"error": e.to_string()})),
                Err(e) => json!({"updated": false, "error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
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
        ("GET", "/api/config") => {
            let cfg = state.cfg.read().await.clone();
            let resp = json!({
                "config_path": state.config_path.to_string_lossy(),
                "config": cfg
            });
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/config") => {
            let parsed: Result<SkyCrashConfig, _> = serde_json::from_str(&body);
            match parsed {
                Ok(new_cfg) => {
                    if let Err(e) = new_cfg.validate_endpoints() {
                        send_json(&mut stream, "400 Bad Request", &json!({"ok": false, "error": e.to_string()})).await?;
                        return Ok(());
                    }
                    let toml_str = toml::to_string_pretty(&new_cfg)?;
                    if let Err(e) = tokio::fs::write(&state.config_path, &toml_str).await {
                        send_json(&mut stream, "500 Internal Server Error", &json!({"ok": false, "error": format!("Failed writing {}: {e}", state.config_path.display())})).await?;
                        return Ok(());
                    }
                    *state.cfg.write().await = new_cfg;
                    send_json(
                        &mut stream,
                        "200 OK",
                        &json!({"ok": true, "saved_to": state.config_path.to_string_lossy()}),
                    )
                    .await?;
                }
                Err(e) => {
                    send_json(&mut stream, "400 Bad Request", &json!({"ok": false, "error": e.to_string()})).await?;
                }
            }
        }
        ("GET", "/api/health") => {
            let cfg = state.cfg.read().await.clone();
            let d1 = D1OmniClient::new(cfg.models.d1_omni.clone())?;
            let qwen4 = Qwen4Client::new(cfg.models.qwen4.clone())?;
            let asr = CohereASRClient::new(cfg.audio.asr.clone())?;
            let tts = PokkaTTSClient::new(cfg.audio.tts.clone())?;

            let t0 = Instant::now();
            let (d1_r, q_r, asr_r, tts_r) = tokio::join!(
                async { let s = Instant::now(); (d1.health().await, s.elapsed().as_millis() as u64) },
                async { let s = Instant::now(); (qwen4.health().await, s.elapsed().as_millis() as u64) },
                async { let s = Instant::now(); (asr.health().await, s.elapsed().as_millis() as u64) },
                async { let s = Instant::now(); (tts.health().await, s.elapsed().as_millis() as u64) },
            );
            let ydo_ok = cfg.actuation.resolved_ydotool_socket().exists();
            let resp = json!({
                "d1_omni": d1_r.0, "d1_ms": d1_r.1,
                "qwen4": q_r.0, "qwen4_ms": q_r.1,
                "asr": asr_r.0, "asr_ms": asr_r.1,
                "tts": tts_r.0, "tts_ms": tts_r.1,
                "ydotoold": ydo_ok,
                "total_ms": t0.elapsed().as_millis() as u64
            });
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("GET", "/api/dump-ui") => {
            let cfg = state.cfg.read().await.clone();
            let resp = match create_compositor_adapter(&cfg) {
                Ok(comp) => match comp.get_active_window().await {
                    Ok(win) => {
                        let ext = AtsPiExtractor::new(cfg.perception.clone());
                        let snap = ext.capture_snapshot(&win, "ui0").await;
                        serde_json::to_value(snap).unwrap_or_else(|e| json!({"error": e.to_string()}))
                    }
                    Err(e) => json!({"error": e.to_string()}),
                },
                Err(e) => json!({"error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/vision-capture") => {
            let cfg = state.cfg.read().await.clone();
            let resp = match create_compositor_adapter(&cfg) {
                Ok(comp) => match comp.get_active_window().await {
                    Ok(win) => {
                        let ext = AtsPiExtractor::new(cfg.perception.clone());
                        let snap = ext.capture_snapshot(&win, "vis0").await;
                        match capture_window_vision(&win, &snap.elements, &cfg.vision).await {
                            Ok(frame) => json!({
                                "ok": true,
                                "data_uri": frame.data_uri,
                                "orig_width": frame.orig_width,
                                "orig_height": frame.orig_height,
                                "scaled_width": frame.scaled_width,
                                "scaled_height": frame.scaled_height,
                                "capture_ms": frame.capture_ms
                            }),
                            Err(e) => json!({"ok": false, "error": e.to_string()}),
                        }
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/calibrate") => {
            let cfg = state.cfg.read().await.clone();
            let resp = match create_compositor_adapter(&cfg) {
                Ok(comp) => match comp.get_active_window().await {
                    Ok(win) => {
                        let cx = win.x + win.width / 2;
                        let cy = win.y + win.height / 2;
                        let ks = Arc::new(KillSwitch::new());
                        let drv = YdotoolDriver::new(cfg.actuation.clone(), ks);
                        match drv.move_absolute(cx, cy).await {
                            Ok(()) => {
                                let actual = comp.get_cursor_pos().await.ok().flatten();
                                json!({"ok": true, "target": [cx, cy], "actual": actual})
                            }
                            Err(e) => json!({"ok": false, "error": e.to_string()}),
                        }
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("GET", "/api/voices") => {
            let cfg = state.cfg.read().await.clone();
            let resp = match PokkaTTSClient::new(cfg.audio.tts.clone()) {
                Ok(tts) => tts
                    .list_voices()
                    .await
                    .unwrap_or_else(|e| json!({"error": e.to_string()})),
                Err(e) => json!({"error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/voices/clone") => {
            let cfg = state.cfg.read().await.clone();
            let resp = match serde_json::from_str::<CloneVoiceRequest>(&body) {
                Ok(req) => match PokkaTTSClient::new(cfg.audio.tts.clone()) {
                    Ok(tts) => {
                        let p = expand_tilde(&req.clip_path);
                        match tts.clone_voice(&req.name, &p).await {
                            Ok(v) => json!({"ok": true, "result": v}),
                            Err(e) => json!({"ok": false, "error": e.to_string()}),
                        }
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/tts/test") => {
            let cfg = state.cfg.read().await.clone();
            let parsed: TtsTestRequest = serde_json::from_str(&body).unwrap_or(TtsTestRequest {
                text: "Sky Crash online.".to_string(),
                voice: None,
            });
            let resp = match PokkaTTSClient::new(cfg.audio.tts.clone()) {
                Ok(tts) => match tts.speak(&parsed.text, parsed.voice.as_deref()).await {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                },
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            };
            send_json(&mut stream, "200 OK", &resp).await?;
        }
        ("POST", "/api/voice/listen") => {
            let cfg = state.cfg.read().await.clone();
            let resp = match (
                CohereASRClient::new(cfg.audio.asr.clone()),
                PokkaTTSClient::new(cfg.audio.tts.clone()),
                D1OmniClient::new(cfg.models.d1_omni.clone()),
            ) {
                (Ok(asr), Ok(tts), Ok(d1)) => {
                    let vc = VoiceController::new(
                        asr,
                        tts,
                        d1,
                        cfg.audio.asr.clone(),
                        cfg.audio.tts.clone(),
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
        ("GET", "/api/runs") => {
            let cfg = state.cfg.read().await.clone();
            let dir = expand_tilde(&cfg.general.trace_dir);
            let mut runs = Vec::new();
            if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
                while let Ok(Some(ent)) = entries.next_entry().await {
                    let p = ent.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        if let Some(name) = p.file_stem().and_then(|s| s.to_str()) {
                            let content = tokio::fs::read_to_string(&p).await.unwrap_or_default();
                            let lines: Vec<Value> = content
                                .lines()
                                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                                .collect();
                            runs.push(json!({
                                "run_id": name,
                                "steps": lines.len(),
                                "records": lines
                            }));
                        }
                    }
                }
            }
            runs.sort_by(|a, b| b["run_id"].as_str().cmp(&a["run_id"].as_str()));
            runs.truncate(20);
            send_json(&mut stream, "200 OK", &json!({"runs": runs})).await?;
        }
        ("POST", "/api/stop") => {
            let _ = KillSwitch::trigger_stop_sentinel(None);
            send_json(&mut stream, "200 OK", &json!({"ok": true})).await?;
        }
        ("POST", "/api/confirm") => {
            if let Ok(req) = serde_json::from_str::<ConfirmRequest>(&body) {
                if let Some(tx) = state.pending_confirm.lock().await.take() {
                    let _ = tx.send((req.approved, req.abort_run));
                }
            }
            send_json(&mut stream, "200 OK", &json!({"ok": true})).await?;
        }
        ("POST", "/api/run") => {
            let req: RunRequest = match serde_json::from_str(&body) {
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
    let cfg = state.cfg.read().await.clone();

    let comp = match create_compositor_adapter(&cfg) {
        Ok(c) => c,
        Err(e) => {
            let _ = state.events_tx.send(
                json!({"type": "run_finished", "status": "Failed", "summary": e.to_string(), "d1_steps": 0, "qwen4_fast_steps": 0, "qwen4_smart_steps": 0}).to_string()
            );
            return;
        }
    };
    let extractor = AtsPiExtractor::new(cfg.perception.clone());
    let driver = YdotoolDriver::new(cfg.actuation.clone(), Arc::clone(&ks));
    let desktop = Arc::new(LiveDesktopBackend::new(
        comp,
        extractor,
        driver,
        Arc::clone(&ks),
        cfg.clone(),
    ));
    let Ok(d1) = D1OmniClient::new(cfg.models.d1_omni.clone()) else { return };
    let Ok(qwen4) = Qwen4Client::new(cfg.models.qwen4.clone()) else { return };

    let mut sec = cfg.security.clone();
    sec.confirm_backend = "voice".to_string(); // routes through WebConfirmHook
    let hook: Arc<dyn VoiceConfirmHook> = Arc::new(WebConfirmHook {
        events_tx: state.events_tx.clone(),
        pending_confirm: state.pending_confirm.clone(),
    });
    let confirm_gate = ConfirmationGate::new(sec, Some(hook));
    let logger = TraceLogger::new(&cfg.general.trace_dir).ok();

    let mut orch = Orchestrator::new(
        cfg.clone(),
        desktop,
        Arc::new(d1),
        Arc::new(qwen4),
        confirm_gate,
        ks,
        logger,
    )
    .with_event_tx(state.events_tx.clone());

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
                if let Ok(tts) = PokkaTTSClient::new(cfg.audio.tts.clone()) {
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
    fn embedded_studio_html_has_all_tabs() {
        assert!(INDEX_HTML.contains("Sky Crash"));
        assert!(INDEX_HTML.contains("/api/config"));
        assert!(INDEX_HTML.contains("/api/vision-capture"));
        assert!(INDEX_HTML.contains("/api/runs"));
        assert!(INDEX_HTML.contains("Endpoints &amp; Settings"));
        assert!(HUD_HTML.contains("Sky Crash HUD"));
        assert!(HUD_HTML.contains("/api/hud/resize"));
    }
}
