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
use crate::models::qwen4_client::{asks_about_screen, looks_like_chat_heuristically, Qwen4Client};
use crate::orchestrator::fsm::{LiveDesktopBackend, Orchestrator, RunOptions, RunResult, RunStatus};
use crate::perception::atspi::AtsPiExtractor;
use crate::perception::vision::capture_window_vision;
use crate::safety::confirm::{ConfirmationGate, VoiceConfirmHook};
use crate::safety::killswitch::{spawn_evdev_mouse_watcher, KillSwitch};
use crate::telemetry::TraceLogger;
use crate::ui::layer_hud::{run_native_layer_hud, HudCommand};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::{broadcast, oneshot, Mutex, RwLock};

const INDEX_HTML: &str = include_str!("index.html");
const HUD_HTML: &str = include_str!("hud.html");

const HUD_WIDTH: i32 = 580;
const HUD_HEIGHT_COMPACT: i32 = 64;
const HUD_HEIGHT_EXPANDED: i32 = 490;
const HUD_TOP_MARGIN: i32 = 12;

#[derive(Clone)]
struct UiState {
    cfg: Arc<RwLock<SkyCrashConfig>>,
    config_path: PathBuf,
    events_tx: broadcast::Sender<String>,
    pending_confirm: Arc<Mutex<Option<oneshot::Sender<(bool, bool)>>>>,
    logs: Arc<Mutex<VecDeque<Value>>>,
    mic_muted: Arc<AtomicBool>,
    active_tts_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    active_ks: Arc<Mutex<Option<Arc<KillSwitch>>>>,
    active_run_abort: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
}

async fn cancel_active_speech(state: &UiState) {
    if let Some(flag) = state.active_tts_cancel.lock().await.take() {
        flag.store(true, Ordering::Relaxed);
    }
}

async fn spawn_managed_run(state: &UiState, req: RunRequest) {
    cancel_active_speech(state).await;
    if let Some(prev_abort) = state.active_run_abort.lock().await.take() {
        prev_abort.abort();
    }
    if let Some(prev_ks) = state.active_ks.lock().await.take() {
        prev_ks.trigger_with_reason("Replaced by new command");
    }
    let st = state.clone();
    let handle = tokio::spawn(async move {
        run_goal_for_ui(st, req).await;
    });
    *state.active_run_abort.lock().await = Some(handle.abort_handle());
}

/// Immediately kill any active run (< 1 ms): cancels TTS, fires the in-memory KillSwitch
/// Notify, aborts the running task handle, clears pending confirm prompts, writes the stop
/// sentinel, and notifies the HUD right away.
async fn kill_active_run(state: &UiState, reason: &str) {
    cancel_active_speech(state).await;
    let _ = KillSwitch::trigger_stop_sentinel(None);
    if let Some(ks) = state.active_ks.lock().await.take() {
        ks.trigger_with_reason(reason.to_string());
    }
    if let Some(handle) = state.active_run_abort.lock().await.take() {
        handle.abort();
    }
    if let Some(tx) = state.pending_confirm.lock().await.take() {
        let _ = tx.send((false, true));
    }
    let cfg = state.cfg.read().await.clone();
    if cfg.actuation.resolved_ydotool_socket().exists() {
        let driver = YdotoolDriver::new(cfg.actuation, Arc::new(KillSwitch::new()));
        driver.release_all_modifiers().await;
    }
    let _ = state.events_tx.send(
        json!({
            "type": "run_finished",
            "status": "Aborted",
            "summary": reason,
            "steps": 0,
            "d1_steps": 0,
            "qwen4_fast_steps": 0,
            "qwen4_smart_steps": 0
        })
        .to_string(),
    );
}

async fn push_log(state: &UiState, level: &str, source: &str, message: impl Into<String>) {
    let msg = message.into();
    let ts = chrono::Local::now().format("%H:%M:%S").to_string();
    let entry = json!({
        "type": "log",
        "ts": ts,
        "level": level,
        "source": source,
        "message": msg
    });
    {
        let mut guard = state.logs.lock().await;
        if guard.len() >= 250 {
            guard.pop_front();
        }
        guard.push_back(entry.clone());
    }
    let _ = state.events_tx.send(entry.to_string());
}

#[derive(Debug, Deserialize)]
struct MuteRequest {
    muted: Option<bool>,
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

/// Return `(target_x, target_y)` centered near the top of the focused (or specified) Hyprland monitor.
async fn hyprland_target_pos(mon_id: Option<i64>) -> (i32, i32) {
    let mut target_x = (1920 - HUD_WIDTH) / 2;
    let mut target_y = HUD_TOP_MARGIN;
    if let Ok(m_out) = Command::new("hyprctl").args(["-j", "monitors"]).output().await {
        if let Ok(mons) = serde_json::from_slice::<Vec<Value>>(&m_out.stdout) {
            let mon = mon_id
                .and_then(|id| {
                    mons.iter()
                        .find(|m| m.get("id").and_then(|v| v.as_i64()) == Some(id))
                })
                .or_else(|| {
                    mons.iter()
                        .find(|m| m.get("focused").and_then(|v| v.as_bool()) == Some(true))
                })
                .or_else(|| mons.first());
            if let Some(m) = mon {
                let scale = m
                    .get("scale")
                    .and_then(|v| v.as_f64())
                    .filter(|s| *s > 0.0)
                    .unwrap_or(1.0);
                let mx = m.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let my = m.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let mw = (m.get("width").and_then(|v| v.as_f64()).unwrap_or(1920.0) / scale)
                    .round() as i32;
                target_x = mx + (mw - HUD_WIDTH) / 2;
                target_y = my + HUD_TOP_MARGIN;
            }
        }
    }
    (target_x, target_y)
}

fn is_hyprland_session() -> bool {
    std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

/// Apply compositor-native always-on-top, pinned, borderless top-center placement for `Sky Crash HUD`.
pub async fn configure_hud_overlay(expanded: bool, wait_for_map: bool) {
    let h = if expanded {
        HUD_HEIGHT_EXPANDED
    } else {
        HUD_HEIGHT_COMPACT
    };

    // Hyprland: register BOTH Hyprland v0.53+ (`windowrule` with `match:`) and legacy (`windowrulev2`)
    // in a single batch call, then enforce float + pin + size + top-center by exact window address.
    if is_hyprland_session() {
        let (tx, ty) = hyprland_target_pos(None).await;
        let cls_re = r"^(sky-crash-hud|.*127\.0\.0\.1__hud.*)$";
        let title_re = r"^(.*Sky Crash HUD.*)$";

        let batch_rules = [
            // Modern Hyprland v0.53–0.57+ unified `windowrule` syntax (zero border, zero shadow, floating, pinned)
            format!("keyword windowrule float on, match:class:{cls_re}"),
            format!("keyword windowrule pin on, match:class:{cls_re}"),
            format!("keyword windowrule border_size 0, match:class:{cls_re}"),
            format!("keyword windowrule no_shadow on, match:class:{cls_re}"),
            format!("keyword windowrule no_blur on, match:class:{cls_re}"),
            format!("keyword windowrule rounding 14, match:class:{cls_re}"),
            format!("keyword windowrule no_anim on, match:class:{cls_re}"),
            format!("keyword windowrule size {HUD_WIDTH} {h}, match:class:{cls_re}"),
            format!("keyword windowrule move {tx} {ty}, match:class:{cls_re}"),
            format!("keyword windowrule float on, match:title:{title_re}"),
            format!("keyword windowrule pin on, match:title:{title_re}"),
            format!("keyword windowrule border_size 0, match:title:{title_re}"),
            format!("keyword windowrule no_shadow on, match:title:{title_re}"),
            format!("keyword windowrule no_blur on, match:title:{title_re}"),
            format!("keyword windowrule rounding 14, match:title:{title_re}"),
            format!("keyword windowrule size {HUD_WIDTH} {h}, match:title:{title_re}"),
            format!("keyword windowrule move {tx} {ty}, match:title:{title_re}"),
            // Legacy Hyprland <0.53 `windowrulev2` syntax
            format!("keyword windowrulev2 float, class:{cls_re}"),
            format!("keyword windowrulev2 pin, class:{cls_re}"),
            format!("keyword windowrulev2 noborder, class:{cls_re}"),
            format!("keyword windowrulev2 noshadow, class:{cls_re}"),
            format!("keyword windowrulev2 rounding 14, class:{cls_re}"),
            format!("keyword windowrulev2 size {HUD_WIDTH} {h}, class:{cls_re}"),
            format!("keyword windowrulev2 move {tx} {ty}, class:{cls_re}"),
        ]
        .join(" ; ");

        let _ = Command::new("hyprctl")
            .args(["--batch", &batch_rules])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;

        // Poll hyprctl -j clients to find the exact HUD window address and enforce float+pin+top-center
        let attempts = if wait_for_map { 45 } else { 1 };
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
        let cls = c
            .get("class")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let init_cls = c
            .get("initialClass")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let title = c.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let init_title = c.get("initialTitle").and_then(|v| v.as_str()).unwrap_or("");
        cls.contains("sky-crash-hud")
            || init_cls.contains("sky-crash-hud")
            || cls.contains("127.0.0.1__hud")
            || init_cls.contains("127.0.0.1__hud")
            || title.contains("Sky Crash HUD")
            || init_title.contains("Sky Crash HUD")
            || title.contains("127.0.0.1:8765/hud")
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

    let (target_x, target_y) = hyprland_target_pos(mon_id).await;
    let sel = format!("address:{addr}");

    // Ensure floating first (Hyprland requires a window to be floating before `pin` succeeds).
    // `setfloating` is idempotent on modern Hyprland; fall back to `togglefloating` only if not floating.
    if !is_floating {
        let _ = Command::new("hyprctl")
            .args([
                "--batch",
                &format!("dispatch setfloating {sel} ; dispatch togglefloating {sel}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        // Re-check floating state so `togglefloating` didn't flip it back if `setfloating` succeeded
        if let Ok(re_out) = Command::new("hyprctl").args(["-j", "clients"]).output().await {
            if let Ok(re_clients) = serde_json::from_slice::<Vec<Value>>(&re_out.stdout) {
                if let Some(w) = re_clients
                    .iter()
                    .find(|c| c.get("address").and_then(|v| v.as_str()) == Some(addr))
                {
                    if !w.get("floating").and_then(|v| v.as_bool()).unwrap_or(false) {
                        let _ = Command::new("hyprctl")
                            .args(["dispatch", "togglefloating", &sel])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .await;
                    }
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Strip HyDE window borders, drop shadows, and lock pill rounding via top-level `setprop`
    let mut batch = Vec::new();
    if !is_pinned {
        batch.push(format!("dispatch pin {sel}"));
    }
    batch.push(format!("setprop {sel} border_size 0"));
    batch.push(format!("setprop {sel} rounding 14"));
    batch.push(format!(
        "dispatch resizewindowpixel exact {HUD_WIDTH} {height},{sel}"
    ));
    batch.push(format!(
        "dispatch movewindowpixel exact {target_x} {target_y},{sel}"
    ));
    batch.push(format!("dispatch alterzorder top,{sel}"));

    let _ = Command::new("hyprctl")
        .args(["--batch", &batch.join(" ; ")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    eprintln!(
        "[sky-crash] locked Hyprland HUD {sel} -> borderless float+pin {HUD_WIDTH}x{height} @ ({target_x},{target_y})"
    );
    true
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

async fn has_flatpak_app(app_id: &str) -> bool {
    if find_in_path("flatpak").is_none() {
        return false;
    }
    Command::new("flatpak")
        .args(["info", app_id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Build the best standalone app-window command `(program, args)` available on this Linux desktop.
async fn resolve_browser_command(
    url: &str,
    width: i32,
    height: i32,
    hud_class: bool,
) -> (String, Vec<String>) {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let profile_dir = if hud_class {
        format!("{runtime}/sky-crash-hud-profile")
    } else {
        format!("{runtime}/sky-crash-ui-profile")
    };
    let class_name = if hud_class {
        "sky-crash-hud"
    } else {
        "sky-crash-ui"
    };
    let ozone_arg = if std::env::var("WAYLAND_DISPLAY")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        "--ozone-platform=wayland".to_string()
    } else {
        "--ozone-platform-hint=auto".to_string()
    };
    let chromium_args = vec![
        format!("--app={url}"),
        format!("--window-size={width},{height}"),
        format!("--class={class_name}"),
        format!("--user-data-dir={profile_dir}"),
        ozone_arg,
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ];

    // 1. Native Chromium-family browsers (frameless --app window)
    let chromium_bins = [
        "helium",
        "helium-browser",
        "helium-bin",
        "chromium",
        "chromium-browser",
        "google-chrome-stable",
        "google-chrome",
        "brave",
        "brave-browser",
        "vivaldi-stable",
        "vivaldi",
        "microsoft-edge-stable",
        "microsoft-edge",
        "thorium-browser",
        "ungoogled-chromium",
    ];
    for bin in chromium_bins {
        if find_in_path(bin).is_some() {
            return (bin.to_string(), chromium_args);
        }
    }

    // Also check common non-PATH locations for Helium
    for extra in [
        "/opt/helium/helium",
        "/usr/local/bin/helium",
        "~/.local/bin/helium",
    ] {
        let p = expand_tilde(extra);
        if p.is_file() {
            return (p.to_string_lossy().to_string(), chromium_args);
        }
    }

    // 2. Flatpak Chromium-family browsers
    let flatpak_chromium = [
        "com.brave.Browser",
        "com.google.Chrome",
        "org.chromium.Chromium",
        "com.vivaldi.Vivaldi",
    ];
    for app_id in flatpak_chromium {
        if has_flatpak_app(app_id).await {
            let mut args = vec!["run".to_string(), app_id.to_string()];
            args.extend(chromium_args);
            return ("flatpak".to_string(), args);
        }
    }

    // 3. Firefox-family standalone window (respects --class on Wayland!)
    let firefox_bins = ["firefox", "zen-browser", "floorp", "librewolf"];
    for bin in firefox_bins {
        if find_in_path(bin).is_some() {
            return (
                bin.to_string(),
                vec![
                    "--new-window".to_string(),
                    format!("--class={class_name}"),
                    format!("--name={class_name}"),
                    url.to_string(),
                ],
            );
        }
    }

    // 4. Generic fallback
    ("xdg-open".to_string(), vec![url.to_string()])
}

/// Launch a frameless native-feeling desktop app window pointing at `url`.
/// Spawns directly so compositor rule syntax changes never swallow the launch;
/// `configure_hud_overlay` then locks float + pin + size + top-center by exact window address.
pub async fn launch_app_window(url: &str, width: i32, height: i32, hud_class: bool) {
    let (prog, args) = resolve_browser_command(url, width, height, hud_class).await;
    eprintln!("[sky-crash] launching window via: {} {}", prog, args.join(" "));

    let _ = Command::new(&prog)
        .args(&args)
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
    let console_url = format!("http://{addr}");
    let url = if hud_mode {
        format!("http://{addr}/hud")
    } else {
        console_url.clone()
    };

    // Single-instance check:
    // - For `sky-crash ui`: if server is already running, just open the Carbon Console window!
    // - For `sky-crash hud`: if an older server is running, ask it to shut down cleanly so the
    //   fresh native Wayland layer-shell HUD takes over cleanly.
    if let Ok(mut existing) = TcpStream::connect(&addr).await {
        if !hud_mode {
            if open_window {
                launch_app_window(&console_url, 1360, 880, false).await;
            }
            return Ok(());
        }
        // Gracefully ask previous instance to yield port 8765 (if supported)
        let _ = existing
            .write_all(b"POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        drop(existing);
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;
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
        cfg: Arc::new(RwLock::new(cfg.clone())),
        config_path: resolved_cfg_path,
        events_tx,
        pending_confirm: Arc::new(Mutex::new(None)),
        logs: Arc::new(Mutex::new(VecDeque::with_capacity(256))),
        mic_muted: Arc::new(AtomicBool::new(false)),
        active_tts_cancel: Arc::new(Mutex::new(None)),
        active_ks: Arc::new(Mutex::new(None)),
        active_run_abort: Arc::new(Mutex::new(None)),
    };

    // Auto-start ydotoold in the background if its socket isn't up yet.
    {
        let st = state.clone();
        let sock = cfg.actuation.resolved_ydotool_socket();
        tokio::spawn(async move {
            ensure_ydotoold_running(&st, &sock).await;
        });
    }
    push_log(
        &state,
        "INFO",
        "SYS",
        format!(
            "Sky Crash started ({}) · d1={} · qwen4={} ({})",
            if hud_mode { "HUD" } else { "Console" },
            cfg.models.d1_omni.base_url,
            cfg.models.qwen4.base_url,
            cfg.models.qwen4.model
        ),
    )
    .await;

    println!(
        "Sky Crash {} running at {url}",
        if hud_mode { "Floating HUD" } else { "Carbon Console" }
    );

    if open_window && hud_mode {
        // Primary path on Wayland (Hyprland / HyDE / KDE Plasma 6):
        // TRUE native `zwlr_layer_shell_v1` `LAYER_OVERLAY` floating carbon-fiber pill!
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HudCommand>();
        let ev_rx = state.events_tx.subscribe();
        let qwen_model = cfg.models.qwen4.model.clone();

        let (native_ready_tx, native_ready_rx) = oneshot::channel::<Result<()>>();
        let hud_handle = std::thread::Builder::new()
            .name("sky-crash-layer-hud".to_string())
            .spawn(move || {
                // Attempt native Wayland layer-shell HUD; notify caller if unsupported
                match crate::ui::wayland_proto::wayland_socket_path() {
                    Ok(_) => {
                        let _ = native_ready_tx.send(Ok(()));
                        run_native_layer_hud(qwen_model, cmd_tx, ev_rx)
                    }
                    Err(e) => {
                        let _ = native_ready_tx.send(Err(e));
                        Ok(())
                    }
                }
            })
            .ok();

        let has_wayland = native_ready_rx.await.ok().and_then(|r| r.ok()).is_some();

        // Dispatch commands from the native Wayland HUD thread into async Sky Crash runtime
        let cmd_state = state.clone();
        let cmd_console_url = console_url.clone();
        let active_mic_stop: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>> =
            Arc::new(Mutex::new(None));
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    HudCommand::RunGoal { goal, vision } => {
                        let _ = cmd_state
                            .events_tx
                            .send(json!({"type": "run_started", "goal": goal}).to_string());
                        spawn_managed_run(
                            &cmd_state,
                            RunRequest {
                                goal,
                                plan_first: false,
                                vision,
                                voice: true,
                                allow_destructive: false,
                            },
                        )
                        .await;
                    }
                    HudCommand::StopListening => {
                        if let Some(flag) = active_mic_stop.lock().await.take() {
                            flag.store(true, Ordering::Relaxed);
                        }
                    }
                    HudCommand::SetMuted(muted) => {
                        cmd_state.mic_muted.store(muted, Ordering::Relaxed);
                        if muted {
                            if let Some(flag) = active_mic_stop.lock().await.take() {
                                flag.store(true, Ordering::Relaxed);
                            }
                        }
                        push_log(
                            &cmd_state,
                            "INFO",
                            "MIC",
                            if muted { "Microphone muted" } else { "Microphone unmuted" },
                        )
                        .await;
                        let _ = cmd_state
                            .events_tx
                            .send(json!({"type": "mute_state", "muted": muted}).to_string());
                    }
                    HudCommand::ListenVoice { vision } => {
                        // Instant barge-in: stop speaking the moment the user clicks Mic!
                        cancel_active_speech(&cmd_state).await;
                        if cmd_state.mic_muted.load(Ordering::Relaxed) {
                            push_log(&cmd_state, "WARN", "MIC", "Blocked recording: microphone is muted").await;
                            let _ = cmd_state
                                .events_tx
                                .send(json!({"type": "mute_state", "muted": true}).to_string());
                            continue;
                        }
                        let stop_flag = Arc::new(AtomicBool::new(false));
                        *active_mic_stop.lock().await = Some(Arc::clone(&stop_flag));
                        let st = cmd_state.clone();
                        let mic_slot = Arc::clone(&active_mic_stop);
                        tokio::spawn(async move {
                            push_log(&st, "INFO", "ASR", "Listening via PipeWire (pw-record --raw)...").await;
                            let _ = st.events_tx.send(json!({"type": "listening"}).to_string());
                            let cfg_snap = st.cfg.read().await.clone();
                            let level_tx = st.events_tx.clone();
                            let on_level: Box<dyn FnMut(f64, bool) + Send> =
                                Box::new(move |rms, speaking| {
                                    let _ = level_tx.send(
                                        json!({"type": "mic_level", "rms": rms, "speaking": speaking})
                                            .to_string(),
                                    );
                                });
                            let transcript = match (
                                CohereASRClient::new(cfg_snap.audio.asr.clone()),
                                PokkaTTSClient::new(cfg_snap.audio.tts.clone()),
                                D1OmniClient::new(cfg_snap.models.d1_omni.clone()),
                            ) {
                                (Ok(asr), Ok(tts), Ok(d1)) => {
                                    let vc = VoiceController::new(
                                        asr,
                                        tts,
                                        d1,
                                        cfg_snap.audio.asr.clone(),
                                        cfg_snap.audio.tts.clone(),
                                    );
                                    match vc
                                        .listen_for_goal_with_hooks(Some(stop_flag), Some(on_level))
                                        .await
                                    {
                                        Ok(t) => t,
                                        Err(e) => {
                                            push_log(&st, "ERR", "ASR", format!("{e}")).await;
                                            let _ = st.events_tx.send(
                                                json!({"type": "error", "message": format!("Mic/ASR: {e}")})
                                                    .to_string(),
                                            );
                                            None
                                        }
                                    }
                                }
                                _ => {
                                    push_log(&st, "ERR", "ASR", "Voice client init failed").await;
                                    let _ = st.events_tx.send(
                                        json!({"type": "error", "message": "Voice client init failed"})
                                            .to_string(),
                                    );
                                    None
                                }
                            };
                            *mic_slot.lock().await = None;
                            if let Some(goal) = transcript.filter(|s| !s.trim().is_empty()) {
                                push_log(&st, "INFO", "ASR", format!("Transcript: \"{goal}\"")).await;
                                let _ = st.events_tx.send(
                                    json!({"type": "transcript", "text": goal}).to_string(),
                                );
                                let _ = st.events_tx.send(
                                    json!({"type": "run_started", "goal": goal}).to_string(),
                                );
                                spawn_managed_run(
                                    &st,
                                    RunRequest {
                                        goal,
                                        plan_first: false,
                                        vision,
                                        voice: true,
                                        allow_destructive: false,
                                    },
                                )
                                .await;
                            } else {
                                push_log(&st, "WARN", "ASR", "No speech detected").await;
                                let _ = st
                                    .events_tx
                                    .send(json!({"type": "transcript", "text": ""}).to_string());
                            }
                        });
                    }
                    HudCommand::Stop => {
                        if let Some(flag) = active_mic_stop.lock().await.take() {
                            flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        kill_active_run(&cmd_state, "Stopped by user").await;
                    }
                    HudCommand::OpenConsole => {
                        launch_app_window(&cmd_console_url, 1360, 880, false).await;
                    }
                    HudCommand::Confirm {
                        approved,
                        abort_run,
                    } => {
                        if let Some(tx) = cmd_state.pending_confirm.lock().await.take() {
                            let _ = tx.send((approved, abort_run));
                        }
                    }
                }
            }
        });

        // Monitor native HUD thread: if it exits cleanly (user clicked ×), exit server too;
        // if Wayland layer-shell failed to connect, fall back to browser HUD window.
        let fallback_url = url.clone();
        if has_wayland {
            if let Some(handle) = hud_handle {
                tokio::task::spawn_blocking(move || match handle.join() {
                    Ok(Ok(())) => {
                        std::process::exit(0);
                    }
                    Ok(Err(e)) => {
                        eprintln!(
                            "[sky-crash] native Wayland layer-shell unavailable ({e}); falling back to browser HUD"
                        );
                        let rt = tokio::runtime::Handle::current();
                        rt.spawn(async move {
                            configure_hud_overlay(false, false).await;
                            launch_app_window(&fallback_url, HUD_WIDTH, HUD_HEIGHT_COMPACT, true).await;
                            configure_hud_overlay(false, true).await;
                        });
                    }
                    Err(_) => {}
                });
            }
        } else {
            let u = url.clone();
            tokio::spawn(async move {
                configure_hud_overlay(false, false).await;
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                launch_app_window(&u, HUD_WIDTH, HUD_HEIGHT_COMPACT, true).await;
                configure_hud_overlay(false, true).await;
            });
        }
    } else if open_window {
        let u = url.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(180)).await;
            launch_app_window(&u, 1360, 880, false).await;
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
            let mut ydo_sock = cfg.actuation.resolved_ydotool_socket();
            if !ydo_sock.exists() {
                ensure_ydotoold_running(&state, &ydo_sock).await;
                ydo_sock = cfg.actuation.resolved_ydotool_socket();
            }
            let ydo_ok = ydo_sock.exists();
            let cdp_ok = match crate::actuation::browser_cdp::BrowserCdpClient::new(
                &cfg.actuation.browser_cdp_url,
            ) {
                Ok(c) => c.is_available().await,
                Err(_) => false,
            };
            let fast_model_ok = if cfg.models.fast_model.enabled {
                match Qwen4Client::new(cfg.models.fast_model.as_qwen_compat_config()) {
                    Ok(fm) => fm.health().await,
                    Err(_) => false,
                }
            } else {
                false
            };
            let dexter_ok = if cfg.models.dexter.enabled {
                match crate::models::dexter_client::DexterClient::new(cfg.models.dexter.clone()) {
                    Ok(dx) => dx.health().await,
                    Err(_) => false,
                }
            } else {
                false
            };
            let resp = json!({
                "d1_omni": d1_r.0, "d1_ms": d1_r.1,
                "qwen4": q_r.0, "qwen4_ms": q_r.1,
                "fast_model": fast_model_ok,
                "fast_model_enabled": cfg.models.fast_model.enabled,
                "dexter": dexter_ok,
                "dexter_enabled": cfg.models.dexter.enabled,
                "cdp": cdp_ok,
                "asr": asr_r.0, "asr_ms": asr_r.1,
                "tts": tts_r.0, "tts_ms": tts_r.1,
                "ydotoold": ydo_ok,
                "ydotool_socket": ydo_sock.display().to_string(),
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
        ("GET", "/api/logs") => {
            let list: Vec<Value> = state.logs.lock().await.iter().cloned().collect();
            let muted = state.mic_muted.load(Ordering::Relaxed);
            send_json(&mut stream, "200 OK", &json!({"logs": list, "muted": muted})).await?;
        }
        ("POST", "/api/logs/clear") => {
            state.logs.lock().await.clear();
            send_json(&mut stream, "200 OK", &json!({"ok": true})).await?;
        }
        ("POST", "/api/audio/mute") => {
            let next = match serde_json::from_str::<MuteRequest>(&body).ok().and_then(|r| r.muted) {
                Some(m) => {
                    state.mic_muted.store(m, Ordering::Relaxed);
                    m
                }
                None => !state.mic_muted.fetch_xor(true, Ordering::Relaxed),
            };
            push_log(
                &state,
                "INFO",
                "MIC",
                if next { "Microphone muted" } else { "Microphone unmuted" },
            )
            .await;
            let _ = state
                .events_tx
                .send(json!({"type": "mute_state", "muted": next}).to_string());
            send_json(&mut stream, "200 OK", &json!({"ok": true, "muted": next})).await?;
        }
        ("POST", "/api/stop") => {
            kill_active_run(&state, "Stopped by user").await;
            send_json(&mut stream, "200 OK", &json!({"ok": true})).await?;
        }
        ("POST", "/api/shutdown") => {
            let _ = send_json(&mut stream, "200 OK", &json!({"ok": true})).await;
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                std::process::exit(0);
            });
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
            spawn_managed_run(&state, req).await;
            send_json(&mut stream, "202 Accepted", &json!({"started": true})).await?;
        }
        _ => {
            send_json(&mut stream, "404 Not Found", &json!({"error": "not found"})).await?;
        }
    }
    Ok(())
}

/// Keep spoken TTS replies crisp and brief like real speech (first sentence, max `max_words`).
fn trim_for_speech(text: &str, max_words: usize) -> String {
    let clean = text.trim();
    if clean.is_empty() {
        return String::new();
    }
    let first_sent = clean
        .split_inclusive(['.', '!', '?'])
        .next()
        .unwrap_or(clean)
        .trim();
    let words: Vec<&str> = first_sent.split_whitespace().collect();
    if words.len() <= max_words {
        first_sent.to_string()
    } else {
        format!("{}...", words[..max_words].join(" "))
    }
}

/// Fire-and-forget short spoken phase cue (non-blocking & instantly cancellable by Stop/Mic).
fn speak_cue_async(state: &UiState, cfg: &SkyCrashConfig, voice_enabled: bool, cue: &'static str) {
    if !voice_enabled || !cfg.audio.tts.enabled {
        return;
    }
    let st = state.clone();
    let cfg_c = cfg.clone();
    tokio::spawn(async move {
        speak_reply_if_enabled(&st, &cfg_c, true, cue).await;
    });
}

async fn speak_reply_if_enabled(state: &UiState, cfg: &SkyCrashConfig, voice_enabled: bool, text: &str) {
    if !voice_enabled || !cfg.audio.tts.enabled || text.trim().is_empty() {
        return;
    }
    let spoken = trim_for_speech(text, 18);
    // Cancel any previous speech before starting a new utterance
    cancel_active_speech(state).await;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    *state.active_tts_cancel.lock().await = Some(Arc::clone(&cancel_flag));

    let _ = state
        .events_tx
        .send(json!({"type": "speaking", "text": spoken}).to_string());
    push_log(state, "INFO", "TTS", format!("Speaking: \"{spoken}\"")).await;
    match PokkaTTSClient::new(cfg.audio.tts.clone()) {
        Ok(tts) => {
            if let Err(e) = tts
                .speak_cancellable(&spoken, None, Some(Arc::clone(&cancel_flag)))
                .await
            {
                if !cancel_flag.load(Ordering::Relaxed) {
                    push_log(state, "ERR", "TTS", format!("Pokka TTS failed: {e:#}")).await;
                    let _ = state.events_tx.send(
                        json!({"type": "error", "message": format!("Pokka TTS: {e}")}).to_string(),
                    );
                }
            }
        }
        Err(e) => {
            push_log(state, "ERR", "TTS", format!("Pokka TTS init: {e}")).await;
            let _ = state.events_tx.send(
                json!({"type": "error", "message": format!("Pokka TTS init: {e}")}).to_string(),
            );
        }
    }
    if cancel_flag.load(Ordering::Relaxed) {
        push_log(state, "INFO", "TTS", "Speech interrupted").await;
    }
    let _ = state
        .events_tx
        .send(json!({"type": "speaking_done"}).to_string());
}

/// Known friendly site aliases mapped to `(full_url, display_name)`.
const SITE_ALIASES: &[(&str, &str, &str)] = &[
    ("youtube", "https://youtube.com", "youtube.com"),
    ("yt", "https://youtube.com", "youtube.com"),
    ("discord", "https://discord.com/app", "discord.com"),
    ("hugging face", "https://huggingface.co", "huggingface.co"),
    ("huggingface", "https://huggingface.co", "huggingface.co"),
    ("hf", "https://huggingface.co", "huggingface.co"),
    ("gmail", "https://mail.google.com", "mail.google.com"),
    ("google mail", "https://mail.google.com", "mail.google.com"),
    ("chatgpt", "https://chatgpt.com", "chatgpt.com"),
    ("chat gpt", "https://chatgpt.com", "chatgpt.com"),
    ("claude", "https://claude.ai", "claude.ai"),
    ("perplexity", "https://perplexity.ai", "perplexity.ai"),
    ("gemini", "https://gemini.google.com", "gemini.google.com"),
    ("github", "https://github.com", "github.com"),
    ("git hub", "https://github.com", "github.com"),
    ("reddit", "https://reddit.com", "reddit.com"),
    ("twitter", "https://x.com", "x.com"),
    ("twitch", "https://twitch.tv", "twitch.tv"),
    ("spotify", "https://open.spotify.com", "open.spotify.com"),
    ("netflix", "https://netflix.com", "netflix.com"),
    ("google", "https://google.com", "google.com"),
    ("google drive", "https://drive.google.com", "drive.google.com"),
    ("google docs", "https://docs.google.com", "docs.google.com"),
    ("google sheets", "https://sheets.google.com", "sheets.google.com"),
    ("google calendar", "https://calendar.google.com", "calendar.google.com"),
    ("google maps", "https://maps.google.com", "maps.google.com"),
    ("wikipedia", "https://wikipedia.org", "wikipedia.org"),
    ("wiki", "https://wikipedia.org", "wikipedia.org"),
    ("amazon", "https://amazon.com", "amazon.com"),
    ("stack overflow", "https://stackoverflow.com", "stackoverflow.com"),
    ("stackoverflow", "https://stackoverflow.com", "stackoverflow.com"),
    ("notion", "https://notion.so", "notion.so"),
    ("slack", "https://app.slack.com", "app.slack.com"),
    ("linear", "https://linear.app", "linear.app"),
    ("figma", "https://figma.com", "figma.com"),
];

/// Instant fast-path for explicit URL / website navigation commands and spoken ASR variants:
/// - `"go to chatgpt.com"`, `"Open up YouTube dot com."`, `"navigate to https://github.com/..."`
/// - `"go to Discord"`, `"Hugging face"`, `"gmail om"`, or bare domains like `"youtube.com"`.
fn try_extract_open_url(goal: &str) -> Option<(String, String)> {
    let lower = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '?' | '!' | ','))
        .trim()
        .to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let prefixes = [
        "open up ",
        "go to ",
        "goto ",
        "open ",
        "navigate to ",
        "visit ",
        "take me to ",
        "launch ",
        "head to ",
        "pull up ",
        "bring up ",
        "load ",
        "switch to ",
        "show me ",
    ];
    let (has_prefix, stripped) = match prefixes.iter().find_map(|p| lower.strip_prefix(p)) {
        Some(rest) => (true, rest.trim().to_string()),
        None => (false, lower),
    };
    let lower = stripped;
    // Strip optional leading articles ("the ")
    let lower = lower
        .strip_prefix("the ")
        .map(str::trim)
        .unwrap_or(lower.as_str());
    // Normalize spoken " dot " and common ASR TLD typos (e.g. "gmail om" -> "gmail.com")
    let normalized = lower.replace(" dot ", ".");
    let asr_tld_fixed = if let Some((base, tld)) = normalized.rsplit_once(' ') {
        match tld {
            "om" | "com" => format!("{base}.com"),
            "org" => format!("{base}.org"),
            "net" => format!("{base}.net"),
            "io" => format!("{base}.io"),
            "ai" => format!("{base}.ai"),
            "co" => format!("{base}.co"),
            "dev" => format!("{base}.dev"),
            "gg" => format!("{base}.gg"),
            "tv" => format!("{base}.tv"),
            _ => normalized.clone(),
        }
    } else {
        normalized.clone()
    };

    // 1. Exact alias match (works for multi-word names like "hugging face" or "google drive")
    let alias_key = normalized.trim_end_matches(|c: char| matches!(c, '"' | '\'' | ',' | '.' | '?' | '!' | ')'));
    if let Some((_, url, display)) = SITE_ALIASES.iter().find(|(k, _, _)| *k == alias_key) {
        return Some(((*url).to_string(), (*display).to_string()));
    }
    // Also match alias when ASR appended a broken TLD like "gmail om"
    if let Some((base, _)) = asr_tld_fixed.split_once('.') {
        if asr_tld_fixed != normalized {
            if let Some((_, url, display)) = SITE_ALIASES.iter().find(|(k, _, _)| *k == base) {
                return Some(((*url).to_string(), (*display).to_string()));
            }
        }
    }

    // 2. Direct domain / URL token match
    let candidate = if asr_tld_fixed.split_whitespace().count() == 1 {
        asr_tld_fixed.as_str()
    } else if has_prefix {
        asr_tld_fixed.split_whitespace().next()?
    } else {
        return None;
    };
    let token = candidate
        .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | '.' | '?' | '!' | ')'))
        .to_string();
    if token.is_empty() || token.contains(' ') {
        return None;
    }
    let is_http = token.starts_with("http://") || token.starts_with("https://");
    let has_tld = [
        ".com", ".org", ".net", ".io", ".ai", ".dev", ".app", ".gg", ".tv", ".edu", ".gov", ".co",
        ".me", ".so", ".sh",
    ]
    .iter()
    .any(|tld| {
        token.ends_with(tld)
            || token.contains(&format!("{tld}/"))
            || token.contains(&format!("{tld}?"))
    });
    if !is_http && !has_tld {
        return None;
    }
    let full_url = if is_http {
        token.clone()
    } else {
        format!("https://{token}")
    };
    let display = full_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    Some((full_url, display))
}

/// Common local Linux/Hyprland app aliases mapped to `(display_name, candidate_binaries)`.
const APP_ALIASES: &[(&str, &str, &[&str])] = &[
    ("terminal", "Terminal", &["kitty", "konsole", "foot", "alacritty", "wezterm"]),
    ("kitty", "Kitty", &["kitty"]),
    ("konsole", "Konsole", &["konsole"]),
    ("foot", "Foot", &["foot"]),
    ("alacritty", "Alacritty", &["alacritty"]),
    ("browser", "Browser", &["helium-browser", "helium", "chromium", "firefox", "brave"]),
    ("helium", "Helium", &["helium-browser", "helium"]),
    ("firefox", "Firefox", &["firefox"]),
    ("chromium", "Chromium", &["chromium"]),
    ("brave", "Brave", &["brave"]),
    ("files", "Files", &["dolphin", "thunar", "nautilus", "nemo"]),
    ("file manager", "Files", &["dolphin", "thunar", "nautilus", "nemo"]),
    ("dolphin", "Dolphin", &["dolphin"]),
    ("thunar", "Thunar", &["thunar"]),
    ("nautilus", "Files", &["nautilus"]),
    ("code", "VS Code", &["code", "codium"]),
    ("vscode", "VS Code", &["code", "codium"]),
    ("vs code", "VS Code", &["code", "codium"]),
    ("feishin", "Feishin", &["feishin"]),
    ("spotify", "Spotify", &["spotify"]),
    ("discord", "Discord", &["discord", "vesktop", "webcord"]),
    ("steam", "Steam", &["steam"]),
    ("obs", "OBS Studio", &["obs"]),
    ("calculator", "Calculator", &["kcalc", "gnome-calculator", "qalculate-gtk", "galculator"]),
    ("settings", "Settings", &["systemsettings", "systemsettings5", "gnome-control-center"]),
    ("proton vpn", "Proton VPN", &["protonvpn-app"]),
    ("protonvpn", "Proton VPN", &["protonvpn-app"]),
];

/// Return `true` when the user asks to update/upgrade the OS packages.
fn try_is_system_update(goal: &str) -> bool {
    let lower = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '?' | '!' | ','))
        .to_lowercase();
    let triggers = [
        "update my system",
        "update system",
        "update the system",
        "system update",
        "upgrade my system",
        "upgrade system",
        "update arch",
        "upgrade arch",
        "update packages",
        "run pacman -syu",
        "pacman -syu",
        "yay -syu",
        "paru -syu",
    ];
    triggers.iter().any(|t| lower == *t || lower.contains(t))
}

/// Match explicit app launch commands like `"open kitty"`, `"launch terminal"`, `"open up code"`.
fn try_extract_open_app(goal: &str) -> Option<(&'static str, &'static [&'static str])> {
    let lower = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '?' | '!' | ','))
        .trim()
        .to_lowercase();
    let prefixes = ["open up ", "open ", "launch ", "start ", "run "];
    let rest = prefixes.iter().find_map(|p| lower.strip_prefix(p))?.trim();
    let rest = rest.strip_prefix("the ").map(str::trim).unwrap_or(rest);
    APP_ALIASES
        .iter()
        .find(|(alias, _, _)| *alias == rest)
        .map(|(_, display, bins)| (*display, *bins))
}

/// Returns `true` if `bin` exists as an executable in `PATH`.
fn bin_in_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return true;
        }
    }
    false
}

/// Spawn the first installed binary from `candidates`, properly detached on KDE/Wayland
/// (uses `kstart`/`kstart5` on KDE Plasma so KWin lifts focus-stealing prevention, otherwise
/// spawns in a fresh `setsid` session so the app never dies with Sky Crash).
fn spawn_first_available(candidates: &[&str]) -> Option<&'static str> {
    let is_kde = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("kde");
    for &bin in candidates {
        if !bin_in_path(bin) {
            continue;
        }
        let mut launched = false;
        if is_kde {
            for launcher in ["kstart", "kstart5"] {
                if bin_in_path(launcher)
                    && Command::new(launcher)
                        .args(["--", bin])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .is_ok()
                {
                    launched = true;
                    break;
                }
            }
        }
        if !launched {
            let mut cmd = Command::new(bin);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(unix)]
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            if cmd.spawn().is_ok() {
                launched = true;
            }
        }
        if launched {
            return Some(match bin {
                "kitty" => "kitty",
                "konsole" => "konsole",
                "foot" => "foot",
                "alacritty" => "alacritty",
                "wezterm" => "wezterm",
                _ => "app",
            });
        }
    }
    None
}

/// Launch a visible terminal running the system updater so the user can review and enter sudo.
fn spawn_system_update_terminal() -> Option<&'static str> {
    let cmd = "if command -v paru >/dev/null 2>&1; then paru -Syu; elif command -v yay >/dev/null 2>&1; then yay -Syu; elif command -v pacman >/dev/null 2>&1; then sudo pacman -Syu; elif command -v apt >/dev/null 2>&1; then sudo apt update && sudo apt upgrade; elif command -v dnf >/dev/null 2>&1; then sudo dnf upgrade; else echo 'No supported package manager found'; fi; echo; read -rp 'Press Enter to close...' _";
    let term_args: &[(&str, &[&str])] = &[
        ("kitty", &["sh", "-lc", cmd]),
        ("konsole", &["-e", "sh", "-lc", cmd]),
        ("foot", &["sh", "-lc", cmd]),
        ("alacritty", &["-e", "sh", "-lc", cmd]),
        ("wezterm", &["start", "--", "sh", "-lc", cmd]),
    ];
    for &(term, args) in term_args {
        if Command::new(term)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return Some(term);
        }
    }
    None
}

fn try_match_desktop_reflex(goal: &str) -> Option<(&'static str, &'static str, &'static [&'static str])> {
    let cleaned = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?'))
        .to_ascii_lowercase();
    match cleaned.as_str() {
        "pause" | "play" | "resume" | "play pause" | "pause music" | "play music"
        | "toggle music" => Some(("Toggled playback.", "playerctl", &["play-pause"])),
        "next track" | "skip song" | "next song" | "skip track" => {
            Some(("Skipping track.", "playerctl", &["next"]))
        }
        "previous track" | "prev track" | "previous song" | "prev song" => {
            Some(("Previous track.", "playerctl", &["previous"]))
        }
        "mute" | "unmute" | "toggle mute" => Some((
            "Toggled mute.",
            "wpctl",
            &["set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"],
        )),
        "volume up" | "louder" | "turn it up" => Some((
            "Volume up.",
            "wpctl",
            &["set-volume", "-l", "1.5", "@DEFAULT_AUDIO_SINK@", "10%+"],
        )),
        "volume down" | "quieter" | "turn it down" => Some((
            "Volume down.",
            "wpctl",
            &["set-volume", "@DEFAULT_AUDIO_SINK@", "10%-"],
        )),
        "next tab" | "switch tab" => Some(("Next tab.", "wtype", &["-M", "ctrl", "-k", "Tab", "-m", "ctrl"])),
        "previous tab" | "prev tab" => Some((
            "Previous tab.",
            "wtype",
            &["-M", "ctrl", "-M", "shift", "-k", "Tab", "-m", "shift", "-m", "ctrl"],
        )),
        "close tab" => Some(("Closed tab.", "wtype", &["-M", "ctrl", "-k", "w", "-m", "ctrl"])),
        "new tab" => Some(("New tab.", "wtype", &["-M", "ctrl", "-k", "t", "-m", "ctrl"])),
        "reopen tab" | "undo close tab" => Some((
            "Reopened tab.",
            "wtype",
            &["-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl"],
        )),
        "refresh" | "reload" | "refresh page" | "reload page" => {
            Some(("Reloading page.", "wtype", &["-M", "ctrl", "-k", "r", "-m", "ctrl"]))
        }
        "scroll down" => Some(("Scrolling down.", "wtype", &["-k", "Page_Down"])),
        "scroll up" => Some(("Scrolling up.", "wtype", &["-k", "Page_Up"])),
        _ => None,
    }
}

/// Split compound requests like `"open gmail and write an email"` or
/// `"go to youtube.com, then search for rust"` into `(head_open_action, tail_task)`.
/// Returns `None` when no compound connector is present or either side is empty.
fn split_compound_command(goal: &str) -> Option<(String, String)> {
    let trimmed = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?'))
        .trim();
    let lower = trimmed.to_lowercase();
    let connectors = [
        ", and then ",
        " and then ",
        ", then ",
        " then ",
        ", and ",
        " and ",
        "; ",
    ];
    let mut best: Option<(usize, usize)> = None;
    for conn in connectors {
        if let Some(pos) = lower.find(conn) {
            match best {
                Some((bpos, blen)) if pos < bpos || (pos == bpos && conn.len() > blen) => {
                    best = Some((pos, conn.len()));
                }
                None => {
                    best = Some((pos, conn.len()));
                }
                _ => {}
            }
        }
    }
    let (pos, len) = best?;
    let head = trimmed[..pos].trim();
    let tail = trimmed[pos + len..].trim();
    if head.is_empty() || tail.is_empty() {
        return None;
    }
    Some((head.to_string(), tail.to_string()))
}

async fn ensure_ydotoold_running(state: &UiState, sock: &std::path::Path) {
    if sock.exists() {
        return;
    }
    // 1. Try systemd user service first (works when install.sh created ydotool.service).
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        Command::new("systemctl")
            .args(["--user", "start", "ydotool.service"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    if sock.exists() {
        push_log(
            state,
            "INFO",
            "YDOTOOL",
            format!("Auto-started ydotool.service ({})", sock.display()),
        )
        .await;
        return;
    }
    // 2. Fallback: spawn ydotoold directly when /dev/uinput is accessible without sudo.
    let sock_str = sock.to_string_lossy().to_string();
    if Command::new("ydotoold")
        .args(["--socket-path", &sock_str, "--socket-perm=0600"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
    {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if sock.exists() {
            push_log(
                state,
                "INFO",
                "YDOTOOL",
                format!("Auto-started ydotoold ({})", sock.display()),
            )
            .await;
        }
    }
}

async fn open_url_fastest(cfg: &SkyCrashConfig, url: &str) -> (&'static str, bool) {
    if !cfg.actuation.browser_cdp_url.trim().is_empty() {
        if let Ok(cdp) =
            crate::actuation::browser_cdp::BrowserCdpClient::new(&cfg.actuation.browser_cdp_url)
        {
            if cdp.open_url_fast(url).await.is_ok() {
                return ("cdp", true);
            }
        }
    }
    let ok = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok();
    ("xdg-open", ok)
}

async fn run_goal_for_ui(state: UiState, req: RunRequest) {
    let _ = KillSwitch::clear_stop_sentinel(None);
    let ks = Arc::new(KillSwitch::new());
    *state.active_ks.lock().await = Some(Arc::clone(&ks));
    let cfg = state.cfg.read().await.clone();
    push_log(&state, "INFO", "RUN", format!("Input: \"{}\"", req.goal)).await;

    // 0. Compound fast-path: when a request asks to open an app/website AND do a follow-up task
    // (e.g. "open gmail and write an email"), System 1 handles the easy opening step immediately
    // (< 50 ms, zero LLM), lets the window/tab settle, and hands only the remaining task onward.
    let mut effective_goal = req.goal.clone();
    let mut compound_opened = false;
    if let Some((head, tail)) = split_compound_command(&req.goal) {
        let comp_for_wait = create_compositor_adapter(&cfg).ok();
        let before_win = match comp_for_wait.as_ref() {
            Some(c) => c.get_active_window().await.ok(),
            None => None,
        };
        if let Some((display, bins)) = try_extract_open_app(&head) {
            if spawn_first_available(bins).is_some() {
                push_log(
                    &state,
                    "INFO",
                    "FAST",
                    format!("Opened app {display} first; remaining task: \"{tail}\""),
                )
                .await;
                speak_cue_async(&state, &cfg, req.voice, "Opening it, then working on it.");
                if let Some(ref c) = comp_for_wait {
                    let _ = crate::actuation::settle::wait_for_window_change(
                        c.as_ref(),
                        before_win.as_ref(),
                        50,
                        1200,
                        &ks,
                    )
                    .await;
                } else {
                    tokio::select! {
                        biased;
                        _ = ks.notified() => return,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(600)) => {}
                    }
                }
                effective_goal = format!(
                    "(Already opened {display} — do NOT reopen a browser or call launch_app.) {tail}"
                );
                compound_opened = true;
            }
        }
        if !compound_opened {
            if let Some((url, display)) = try_extract_open_url(&head) {
                let (via, spawn_ok) = open_url_fastest(&cfg, &url).await;
                if spawn_ok {
                    push_log(
                        &state,
                        "INFO",
                        "FAST",
                        format!("Opened {display} ({url}) via {via}; remaining task: \"{tail}\""),
                    )
                    .await;
                    speak_cue_async(&state, &cfg, req.voice, "Opening it, then working on it.");
                    let max_wait = if via == "cdp" { 700 } else { 1400 };
                    if let Some(ref c) = comp_for_wait {
                        let _ = crate::actuation::settle::wait_for_window_change(
                            c.as_ref(),
                            before_win.as_ref(),
                            50,
                            max_wait,
                            &ks,
                        )
                        .await;
                    } else {
                        tokio::select! {
                            biased;
                            _ = ks.notified() => return,
                            _ = tokio::time::sleep(std::time::Duration::from_millis(max_wait / 2)) => {}
                        }
                    }
                    effective_goal = format!(
                        "(Already opened {display} — do NOT reopen a browser or call launch_app.) {tail}"
                    );
                    compound_opened = true;
                }
            }
        }
    }

    // 0a. Safe system update reflex: opens a visible terminal so the user reviews & enters sudo.
    if !compound_opened && try_is_system_update(&effective_goal) {
        if let Some(term) = spawn_system_update_terminal() {
            let reply = format!("Opened {term} to update your system.");
            push_log(&state, "INFO", "FAST", format!("Launched system update in {term}")).await;
            let _ = state.events_tx.send(
                json!({
                    "type": "run_finished",
                    "status": "Done",
                    "summary": reply,
                    "steps": 1,
                    "d1_steps": 1,
                    "qwen4_fast_steps": 0,
                    "qwen4_smart_steps": 0
                })
                .to_string(),
            );
            speak_reply_if_enabled(&state, &cfg, req.voice, &reply).await;
            return;
        }
        push_log(&state, "ERR", "FAST", "No supported terminal found for system update".to_string()).await;
    }

    // 0b. Ultra-fast local app launcher reflex (< 50 ms, zero LLM wait)
    if !compound_opened {
        if let Some((display, bins)) = try_extract_open_app(&effective_goal) {
        if spawn_first_available(bins).is_some() {
            let reply = format!("Opening {display}.");
            push_log(&state, "INFO", "FAST", format!("Launched app: {display} ({bins:?})")).await;
            let _ = state.events_tx.send(
                json!({
                    "type": "run_finished",
                    "status": "Done",
                    "summary": reply,
                    "steps": 1,
                    "d1_steps": 1,
                    "qwen4_fast_steps": 0,
                    "qwen4_smart_steps": 0
                })
                .to_string(),
            );
            speak_reply_if_enabled(&state, &cfg, req.voice, &reply).await;
            return;
        }
        }
    }

    // 0d. Instant desktop / media / tab reflex (< 50 ms, zero LLM wait)
    if !compound_opened {
        if let Some((reply, program, args)) = try_match_desktop_reflex(&effective_goal) {
        let spawn_ok = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok();
        if spawn_ok {
            push_log(
                &state,
                "INFO",
                "FAST",
                format!("Desktop reflex: {program} {args:?}"),
            )
            .await;
            let _ = state.events_tx.send(
                json!({
                    "type": "run_finished",
                    "status": "Done",
                    "summary": reply,
                    "steps": 1,
                    "d1_steps": 1,
                    "qwen4_fast_steps": 0,
                    "qwen4_smart_steps": 0
                })
                .to_string(),
            );
            speak_reply_if_enabled(&state, &cfg, req.voice, reply).await;
            return;
        }
        }
    }

    // 0c. Ultra-fast direct URL reflex (CDP ~5-15 ms when available, else xdg-open < 50 ms)
    if !compound_opened {
        if let Some((url, display)) = try_extract_open_url(&effective_goal) {
        let (via, spawn_ok) = open_url_fastest(&cfg, &url).await;
        if spawn_ok {
            let reply = format!("Opening {display}.");
            push_log(&state, "INFO", "FAST", format!("Opened URL directly via {via}: {url}")).await;
            let _ = state.events_tx.send(
                json!({
                    "type": "run_finished",
                    "status": "Done",
                    "summary": reply,
                    "steps": 1,
                    "d1_steps": 1,
                    "qwen4_fast_steps": 0,
                    "qwen4_smart_steps": 0
                })
                .to_string(),
            );
            speak_reply_if_enabled(&state, &cfg, req.voice, &reply).await;
            return;
        }
        }
    }

    let d1 = match D1OmniClient::new(cfg.models.d1_omni.clone()) {
        Ok(c) => c,
        Err(e) => {
            push_log(&state, "ERR", "D1", format!("d1-omni init: {e}")).await;
            let _ = state.events_tx.send(
                json!({"type": "error", "message": format!("d1-omni init: {e}")}).to_string(),
            );
            return;
        }
    };
    let qwen4 = match Qwen4Client::new(cfg.models.qwen4.clone()) {
        Ok(c) => c,
        Err(e) => {
            push_log(&state, "ERR", "QWEN4", format!("Qwen4 init: {e}")).await;
            let _ = state.events_tx.send(
                json!({"type": "error", "message": format!("Qwen4 init: {e}")}).to_string(),
            );
            return;
        }
    };

    // Smart Intent Routing: greetings, questions, and screen-description queries go directly to
    // conversational Qwen4 (no ydotoold required, no random desktop clicking, no meta-commentary!).
    let is_chat = if compound_opened || req.plan_first {
        false
    } else if let Some(h) = looks_like_chat_heuristically(&effective_goal) {
        h
    } else {
        d1.classify_is_chat(&effective_goal).await.unwrap_or(false)
    };

    if is_chat {
        let mut screen_ctx = None;
        let mut screenshot_uri = None;
        if asks_about_screen(&effective_goal) || req.vision {
            speak_cue_async(&state, &cfg, req.voice, "Checking your screen.");
            if let Ok(comp) = create_compositor_adapter(&cfg) {
                if let Ok(win) = comp.get_active_window().await {
                    let ext = AtsPiExtractor::new(cfg.perception.clone());
                    let snap = ext.capture_snapshot(&win, "chat0").await;
                    screen_ctx = Some(format!(
                        "Window: {} ({})\nUI:\n{}",
                        win.title, win.app_class, snap.ui_dsl
                    ));
                    match capture_window_vision(&win, &snap.elements, &cfg.vision).await {
                        Ok(frame) => {
                            push_log(
                                &state,
                                "INFO",
                                "VISION",
                                format!(
                                    "Captured {}x{} screenshot ({}ms) for screen Q&A",
                                    frame.scaled_width, frame.scaled_height, frame.capture_ms
                                ),
                            )
                            .await;
                            screenshot_uri = Some(frame.data_uri);
                        }
                        Err(e) => {
                            push_log(&state, "WARN", "VISION", format!("Screenshot skipped: {e}"))
                                .await;
                        }
                    }
                }
            }
        }
        push_log(&state, "INFO", "QWEN4", "Routed to fast conversational chat mode").await;
        if !(asks_about_screen(&effective_goal) || req.vision) {
            speak_cue_async(&state, &cfg, req.voice, "Let me check.");
        }
        let chat_res = if cfg.models.fast_model.enabled {
            match Qwen4Client::new(cfg.models.fast_model.as_qwen_compat_config()) {
                Ok(fm) => match fm
                    .chat_reply(&effective_goal, screen_ctx.as_deref(), screenshot_uri.as_deref())
                    .await
                {
                    Ok(ok) => Ok(ok),
                    Err(_) => {
                        qwen4
                            .chat_reply(&effective_goal, screen_ctx.as_deref(), screenshot_uri.as_deref())
                            .await
                    }
                },
                Err(_) => {
                    qwen4
                        .chat_reply(&effective_goal, screen_ctx.as_deref(), screenshot_uri.as_deref())
                        .await
                }
            }
        } else {
            qwen4
                .chat_reply(&effective_goal, screen_ctx.as_deref(), screenshot_uri.as_deref())
                .await
        };
        match chat_res {
            Ok((reply, usage)) => {
                push_log(
                    &state,
                    "INFO",
                    "QWEN4",
                    format!("Reply ({}ms): {reply}", usage.latency_ms),
                )
                .await;
                let _ = state.events_tx.send(
                    json!({
                        "type": "run_finished",
                        "status": "Done",
                        "summary": reply,
                        "steps": 1,
                        "d1_steps": 0,
                        "qwen4_fast_steps": 1,
                        "qwen4_smart_steps": 0
                    })
                    .to_string(),
                );
                speak_reply_if_enabled(&state, &cfg, req.voice, &reply).await;
            }
            Err(e) => {
                push_log(&state, "ERR", "QWEN4", format!("Chat failed: {e:#}")).await;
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
        return;
    }

    if !compound_opened {
        if req.plan_first {
            speak_cue_async(&state, &cfg, req.voice, "One moment, planning that.");
        } else {
            speak_cue_async(&state, &cfg, req.voice, "Working on it.");
        }
    }

    if !cfg.actuation.resolved_ydotool_socket().exists() {
        ensure_ydotoold_running(&state, &cfg.actuation.resolved_ydotool_socket()).await;
    }
    if !cfg.actuation.resolved_ydotool_socket().exists() {
        push_log(
            &state,
            "WARN",
            "YDOTOOL",
            format!(
                "ydotoold socket missing at {} — desktop clicks/typing need ydotoold running",
                cfg.actuation.resolved_ydotool_socket().display()
            ),
        )
        .await;
    }

    let comp = match create_compositor_adapter(&cfg) {
        Ok(c) => c,
        Err(e) => {
            push_log(&state, "ERR", "COMP", format!("{e}")).await;
            let _ = state.events_tx.send(
                json!({"type": "run_finished", "status": "Failed", "summary": e.to_string(), "d1_steps": 0, "qwen4_fast_steps": 0, "qwen4_smart_steps": 0}).to_string()
            );
            return;
        }
    };
    let extractor = AtsPiExtractor::new(cfg.perception.clone());
    let driver = YdotoolDriver::new(cfg.actuation.clone(), Arc::clone(&ks));
    let driver_abort = driver.clone();
    let ks_watch = Arc::clone(&ks);
    let (_mouse_guard, evdev_count) = spawn_evdev_mouse_watcher(Arc::clone(&ks));
    if evdev_count > 0 {
        push_log(
            &state,
            "INFO",
            "SAFETY",
            format!("Instant mouse-move abort armed on {evdev_count} physical pointer device(s)"),
        )
        .await;
    }
    let desktop = Arc::new(LiveDesktopBackend::new(
        comp,
        extractor,
        driver,
        Arc::clone(&ks),
        cfg.clone(),
    ));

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

    let run_res = tokio::select! {
        biased;
        _ = ks_watch.notified() => {
            cancel_active_speech(&state).await;
            if cfg.actuation.resolved_ydotool_socket().exists() {
                driver_abort.release_all_modifiers().await;
            }
            let reason = ks_watch
                .reason()
                .unwrap_or_else(|| "Aborted by kill-switch".to_string());
            Ok(RunResult {
                status: RunStatus::Aborted,
                summary: reason,
                steps: 0,
                d1_steps: 0,
                qwen4_fast_steps: 0,
                qwen4_smart_steps: 0,
            })
        }
        res = orch.run(
            &effective_goal,
            RunOptions {
                plan_first: req.plan_first,
                force_vision: req.vision,
                allow_destructive: req.allow_destructive,
            },
        ) => res,
    };

    drop(_mouse_guard);

    match run_res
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
            push_log(
                &state,
                "INFO",
                "RUN",
                format!("Finished ({:?}): {}", res.status, res.summary),
            )
            .await;
            if res.status != RunStatus::Aborted {
                speak_reply_if_enabled(&state, &cfg, req.voice, &res.summary).await;
            } else {
                cancel_active_speech(&state).await;
            }
        }
        Err(e) => {
            push_log(&state, "ERR", "RUN", format!("Run failed: {e:#}")).await;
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
    fn fast_url_reflex_extracts_domains() {
        assert_eq!(
            try_extract_open_url("go to chatgpt.com"),
            Some(("https://chatgpt.com".to_string(), "chatgpt.com".to_string()))
        );
        assert_eq!(
            try_extract_open_url("Open https://github.com/23wert234-cell/sky-crash"),
            Some((
                "https://github.com/23wert234-cell/sky-crash".to_string(),
                "github.com/23wert234-cell/sky-crash".to_string()
            ))
        );
        assert_eq!(
            try_extract_open_url("youtube.com"),
            Some(("https://youtube.com".to_string(), "youtube.com".to_string()))
        );
        assert_eq!(
            try_extract_open_url("Open up YouTube dot com."),
            Some(("https://youtube.com".to_string(), "youtube.com".to_string()))
        );
        assert_eq!(
            try_extract_open_url("go to Discord"),
            Some(("https://discord.com/app".to_string(), "discord.com".to_string()))
        );
        assert_eq!(
            try_extract_open_url("Hugging face"),
            Some(("https://huggingface.co".to_string(), "huggingface.co".to_string()))
        );
        assert_eq!(
            try_extract_open_url("gmail om"),
            Some(("https://mail.google.com".to_string(), "mail.google.com".to_string()))
        );
        assert_eq!(try_extract_open_url("hello there"), None);
        assert_eq!(try_extract_open_url("check youtube.com later"), None);
    }

    #[test]
    fn fast_app_and_system_update_reflexes() {
        assert_eq!(try_extract_open_app("open kitty").map(|x| x.0), Some("Kitty"));
        assert_eq!(
            try_extract_open_app("Launch terminal.").map(|x| x.0),
            Some("Terminal")
        );
        assert_eq!(try_extract_open_app("open up code").map(|x| x.0), Some("VS Code"));
        assert_eq!(try_extract_open_app("open unknownthing123"), None);

        assert!(try_is_system_update("update my system"));
        assert!(try_is_system_update("Upgrade Arch."));
        assert!(try_is_system_update("run pacman -Syu"));
        assert!(!try_is_system_update("hello there"));
    }

    #[test]
    fn fast_desktop_reflex_matches_media_volume_and_tabs() {
        assert_eq!(try_match_desktop_reflex("pause music").map(|x| x.0), Some("Toggled playback."));
        assert_eq!(try_match_desktop_reflex("Next tab.").map(|x| x.0), Some("Next tab."));
        assert_eq!(try_match_desktop_reflex("volume up").map(|x| x.0), Some("Volume up."));
        assert_eq!(try_match_desktop_reflex("close tab").map(|x| x.0), Some("Closed tab."));
        assert_eq!(try_match_desktop_reflex("scroll down").map(|x| x.0), Some("Scrolling down."));
        assert_eq!(try_match_desktop_reflex("tell me a joke"), None);
    }

    #[test]
    fn splits_compound_open_and_task_commands() {
        assert_eq!(
            split_compound_command("open gmail and write an email"),
            Some(("open gmail".to_string(), "write an email".to_string()))
        );
        assert_eq!(
            split_compound_command("Open up YouTube dot com, then search for rust."),
            Some((
                "Open up YouTube dot com".to_string(),
                "search for rust".to_string()
            ))
        );
        assert_eq!(
            split_compound_command("open kitty; run htop"),
            Some(("open kitty".to_string(), "run htop".to_string()))
        );
        assert_eq!(split_compound_command("open gmail"), None);
        assert_eq!(split_compound_command("open google drive"), None);
    }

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
