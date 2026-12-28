//! Clap CLI entrypoint for `sky-crash`.

use crate::actuation::ydotool::YdotoolDriver;
use crate::audio::asr::CohereASRClient;
use crate::audio::tts::PokkaTTSClient;
use crate::audio::voice_loop::VoiceController;
use crate::compositor::{create_compositor_adapter, detect_compositor};
use crate::config::{load_config, SkyCrashConfig};
use crate::models::d1_client::D1OmniClient;
use crate::models::qwen4_client::Qwen4Client;
use crate::orchestrator::fsm::{LiveDesktopBackend, Orchestrator, RunOptions};
use crate::perception::atspi::AtsPiExtractor;
use crate::safety::confirm::{ConfirmationGate, VoiceConfirmHook};
use crate::safety::killswitch::KillSwitch;
use crate::telemetry::TraceLogger;
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::process::Command;

#[derive(Debug, Parser)]
#[command(name = "sky-crash", version, about = "Fast local Linux Wayland desktop automation (d1-omni-600M + Qwen4-35B-A3B + Cohere ASR + Pokka TTS)")]
pub struct Cli {
    #[arg(long, global = true, help = "Path to config.toml")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Execute a desktop automation goal
    Run {
        goal: String,
        #[arg(long)]
        plan_first: bool,
        #[arg(long)]
        vision: bool,
        #[arg(long)]
        voice: bool,
        #[arg(long)]
        allow_destructive: bool,
    },
    /// Hands-free voice command loop (Cohere ASR + Pokka TTS + d1-omni + Qwen4)
    Voice {
        #[arg(long)]
        plan_first: bool,
    },
    /// Verify Wayland compositor, AT-SPI2, ydotool, ASR, TTS, d1-omni, and Qwen4 endpoints
    Doctor,
    /// Calibrate ydotool absolute cursor accuracy against active window center
    Calibrate,
    /// Dump current active window UI-DSL v1 snapshot
    DumpUi,
    /// Manage Pokka 1.0 TTS voices (list or clone)
    Voices {
        #[command(subcommand)]
        action: VoicesAction,
    },
    /// Launch the Skydive/OpenSky-style floating top-center HUD pill (always-on-top overlay)
    Hud {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8765)]
        port: u16,
        #[arg(long, help = "Do not auto-open the floating HUD window")]
        no_open: bool,
    },
    /// Launch the standalone Sky Crash Studio App Window (auto-opens frameless desktop window)
    Ui {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8765)]
        port: u16,
        #[arg(long, help = "Do not auto-open the desktop app window")]
        no_open: bool,
    },
    /// Self-update Sky Crash from GitHub (git pull + cargo build --release + install)
    Update,
    /// Trigger emergency stop sentinel file immediately
    Stop,
}

#[derive(Debug, Subcommand)]
pub enum VoicesAction {
    List,
    Clone { name: String, clip_path: PathBuf },
}

pub async fn run_cli() -> Result<()> {
    let cli = Cli::parse();

    if matches!(cli.command, Commands::Stop) {
        let p = KillSwitch::trigger_stop_sentinel(None)?;
        println!("Stop sentinel created: {}", p.display());
        return Ok(());
    }

    let cfg = load_config(cli.config.as_deref())?;

    match cli.command {
        Commands::Doctor => cmd_doctor(&cfg).await,
        Commands::DumpUi => cmd_dump_ui(&cfg).await,
        Commands::Calibrate => cmd_calibrate(&cfg).await,
        Commands::Voices { action } => cmd_voices(&cfg, action).await,
        Commands::Run {
            goal,
            plan_first,
            vision,
            voice,
            allow_destructive,
        } => cmd_run(&cfg, &goal, plan_first, vision, voice, allow_destructive).await,
        Commands::Voice { plan_first } => cmd_voice(&cfg, plan_first).await,
        Commands::Hud {
            host,
            port,
            no_open,
        } => {
            crate::ui::server::serve_ui(cfg, cli.config, &host, port, !no_open, true).await
        }
        Commands::Ui {
            host,
            port,
            no_open,
        } => {
            crate::ui::server::serve_ui(cfg, cli.config, &host, port, !no_open, false).await
        }
        Commands::Update => {
            let res = crate::updater::perform_self_update().await?;
            println!("{}", res.message);
            Ok(())
        }
        Commands::Stop => unreachable!(),
    }
}

async fn cmd_doctor(cfg: &SkyCrashConfig) -> Result<()> {
    println!("=== Sky Crash Doctor ===");
    let wayland = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    println!(
        "[{}] WAYLAND_DISPLAY={:?}",
        if wayland.is_empty() { "FAIL" } else { "OK" },
        wayland
    );

    match detect_compositor(&cfg.general.compositor) {
        Ok(c) => println!("[OK] Compositor: {c:?}"),
        Err(e) => println!("[FAIL] Compositor: {e}"),
    }

    let sock = cfg.actuation.resolved_ydotool_socket();
    println!(
        "[{}] ydotoold socket: {}",
        if sock.exists() { "OK" } else { "FAIL" },
        sock.display()
    );

    for bin in ["ydotool", "wl-copy", "wl-paste", "grim", "spectacle", "pw-record", "pw-play"] {
        let ok = Command::new("which")
            .arg(bin)
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        println!("[{}] binary: {bin}", if ok { "OK" } else { "WARN" });
    }

    let d1 = D1OmniClient::new(cfg.models.d1_omni.clone())?;
    println!(
        "[{}] System 1 d1-omni-600M ({})",
        if d1.health().await { "OK" } else { "FAIL" },
        cfg.models.d1_omni.base_url
    );

    let qwen4 = Qwen4Client::new(cfg.models.qwen4.clone())?;
    println!(
        "[{}] System 2 Qwen4-35B-A3B ({})",
        if qwen4.health().await { "OK" } else { "FAIL" },
        cfg.models.qwen4.base_url
    );

    let asr = CohereASRClient::new(cfg.audio.asr.clone())?;
    println!(
        "[{}] Cohere ASR ({})",
        if asr.health().await { "OK" } else { "FAIL" },
        cfg.audio.asr.base_url
    );

    let tts = PokkaTTSClient::new(cfg.audio.tts.clone())?;
    println!(
        "[{}] Pokka TTS ({})",
        if tts.health().await { "OK" } else { "FAIL" },
        cfg.audio.tts.base_url
    );

    Ok(())
}

async fn cmd_dump_ui(cfg: &SkyCrashConfig) -> Result<()> {
    let comp = create_compositor_adapter(cfg)?;
    let win = comp.get_active_window().await?;
    let extractor = AtsPiExtractor::new(cfg.perception.clone());
    let snap = extractor.capture_snapshot(&win, "dump0").await;
    println!("{}", snap.ui_dsl);
    eprintln!(
        "elements={} a11y={} coord_space={} extract_ms={}ms",
        snap.elements.len(),
        snap.a11y_available,
        snap.coord_space,
        snap.extract_ms
    );
    Ok(())
}

async fn cmd_calibrate(cfg: &SkyCrashConfig) -> Result<()> {
    let comp = create_compositor_adapter(cfg)?;
    let win = comp.get_active_window().await?;
    let cx = win.x + win.width / 2;
    let cy = win.y + win.height / 2;
    let ks = Arc::new(KillSwitch::new());
    let driver = YdotoolDriver::new(cfg.actuation.clone(), ks);
    driver.move_absolute(cx, cy).await?;
    println!("Commanded cursor to active window center: ({cx}, {cy})");
    if let Some((ax, ay)) = comp.get_cursor_pos().await? {
        let dx = (ax - cx).abs();
        let dy = (ay - cy).abs();
        println!("Observed cursor position: ({ax}, {ay}) — drift dx={dx}px dy={dy}px");
        if dx <= 2 && dy <= 2 {
            println!("[OK] Calibration within <= 2px tolerance.");
        } else {
            println!("[WARN] Drift detected! Ensure ydotoold virtual device uses accel_profile = flat.");
        }
    } else {
        println!("Compositor did not report cursorpos; verify cursor visually at window center.");
    }
    Ok(())
}

async fn cmd_voices(cfg: &SkyCrashConfig, action: VoicesAction) -> Result<()> {
    let tts = PokkaTTSClient::new(cfg.audio.tts.clone())?;
    match action {
        VoicesAction::List => {
            let v = tts.list_voices().await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        VoicesAction::Clone { name, clip_path } => {
            let v = tts.clone_voice(&name, &clip_path).await?;
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
    }
    Ok(())
}

async fn cmd_run(
    cfg: &SkyCrashConfig,
    goal: &str,
    plan_first: bool,
    vision: bool,
    voice: bool,
    allow_destructive: bool,
) -> Result<()> {
    let _ = KillSwitch::clear_stop_sentinel(None);
    let ks = Arc::new(KillSwitch::new());
    ks.install_signal_handlers();

    let comp = create_compositor_adapter(cfg)?;
    let extractor = AtsPiExtractor::new(cfg.perception.clone());
    let driver = YdotoolDriver::new(cfg.actuation.clone(), Arc::clone(&ks));
    let desktop = Arc::new(LiveDesktopBackend::new(
        comp,
        extractor,
        driver,
        Arc::clone(&ks),
        cfg.clone(),
    ));

    let d1 = Arc::new(D1OmniClient::new(cfg.models.d1_omni.clone())?);
    let qwen4 = Arc::new(Qwen4Client::new(cfg.models.qwen4.clone())?);

    let voice_ctrl = if voice {
        let asr = CohereASRClient::new(cfg.audio.asr.clone())?;
        let tts = PokkaTTSClient::new(cfg.audio.tts.clone())?;
        Some(Arc::new(VoiceController::new(
            asr,
            tts,
            (*d1).clone(),
            cfg.audio.asr.clone(),
            cfg.audio.tts.clone(),
        )))
    } else {
        None
    };

    let mut sec = cfg.security.clone();
    if voice {
        sec.confirm_backend = "voice".to_string();
    }
    let voice_hook: Option<Arc<dyn VoiceConfirmHook>> =
        voice_ctrl.as_ref().map(|v| Arc::clone(v) as Arc<dyn VoiceConfirmHook>);
    let confirm_gate = ConfirmationGate::new(sec, voice_hook);
    let logger = TraceLogger::new(&cfg.general.trace_dir).ok();

    let mut orch = Orchestrator::new(
        cfg.clone(),
        desktop,
        d1,
        qwen4,
        confirm_gate,
        ks,
        logger,
    );

    let res = orch
        .run(
            goal,
            RunOptions {
                plan_first,
                force_vision: vision,
                allow_destructive,
            },
        )
        .await?;

    println!(
        "Status: {:?} | Steps: {} (d1_omni={}, qwen4_fast={}, qwen4_smart={})\nSummary: {}",
        res.status, res.steps, res.d1_steps, res.qwen4_fast_steps, res.qwen4_smart_steps, res.summary
    );
    if let Some(vc) = voice_ctrl {
        vc.speak_status(&res.summary).await;
    }
    Ok(())
}

async fn cmd_voice(cfg: &SkyCrashConfig, plan_first: bool) -> Result<()> {
    let asr = CohereASRClient::new(cfg.audio.asr.clone())?;
    let tts = PokkaTTSClient::new(cfg.audio.tts.clone())?;
    let d1 = D1OmniClient::new(cfg.models.d1_omni.clone())?;
    let vc = VoiceController::new(asr, tts, d1, cfg.audio.asr.clone(), cfg.audio.tts.clone());
    vc.speak_status("Sky Crash ready. Speak your command.").await;
    println!("Listening via PipeWire + Cohere ASR (:8010)...");
    if let Some(goal) = vc.listen_for_goal().await? {
        println!("Transcribed goal: {goal}");
        vc.speak_status(&format!("Working on: {goal}")).await;
        cmd_run(cfg, &goal, plan_first, false, true, false).await?;
    } else {
        println!("No goal captured or stopped.");
    }
    Ok(())
}
