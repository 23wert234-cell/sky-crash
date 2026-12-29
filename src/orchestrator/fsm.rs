//! Deterministic 3-tier FSM orchestrator (`d1-omni-600M` -> `Qwen4 fast` -> `Qwen4 smart/xhigh`).

use crate::actuation::settle::wait_for_ui_settle;
use crate::actuation::ydotool::{ActuationError, YdotoolDriver};
use crate::compositor::CompositorAdapter;
use crate::config::SkyCrashConfig;
use crate::models::d1_client::D1OmniClient;
use crate::models::dexter_client::{DexterClient, DexterDecision};
use crate::models::prompts::{QWEN4_FAST_SYSTEM_PROMPT, QWEN4_SMART_SYSTEM_PROMPT};
use crate::models::qwen4_client::Qwen4Client;
use crate::orchestrator::history::PromptHistoryBuilder;
use crate::orchestrator::router::{
    canonical_action_key, detect_action_loop, interpret_d1_decision, is_browser,
    select_top_candidates, should_plan_upfront, D1RouteDecision,
};
use crate::perception::atspi::AtsPiExtractor;
use crate::perception::vision::{backproject_normalized_xy, capture_window_vision};
use crate::safety::confirm::ConfirmationGate;
use crate::safety::killswitch::KillSwitch;
use crate::safety::policy::{classify_risk, redact_action_for_log};
use crate::telemetry::{TraceLogger, TraceRecord};
use crate::types::{
    ActionLogEntry, D1Response, LLMUsage, MouseButton, RecoveryPlan, RecoveryStrategy, RiskLevel,
    ScrollDirection, Subgoal, SubgoalStatus, TierName, ToolCall, UIDiff, UISnapshot, VisionFrame,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[async_trait]
pub trait DesktopBackend: Send + Sync {
    async fn perceive(&self, snapshot_id: &str) -> Result<UISnapshot>;
    async fn capture_vision(&self, snap: &UISnapshot) -> Result<VisionFrame>;
    async fn execute_tool(
        &self,
        action: &ToolCall,
        snap: &UISnapshot,
        vision: Option<&VisionFrame>,
    ) -> Result<String, ActuationError>;
    async fn settle(&self, before: &UISnapshot, next_snap_id: &str) -> Result<(UISnapshot, UIDiff, u64), ActuationError>;
}

#[async_trait]
pub trait D1Backend: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn evaluate_ui_step(
        &self,
        goal: &str,
        subgoal: Option<&Subgoal>,
        hints: &str,
        recent_actions: &[String],
        ui_dsl: &str,
        candidate_map: &BTreeMap<String, String>,
        screenshot_uri: Option<&str>,
    ) -> Result<D1Response>;
}

#[async_trait]
pub trait Qwen4Backend: Send + Sync {
    async fn fast_tool_call(&self, messages: &[Value]) -> Result<(ToolCall, LLMUsage)>;
    async fn smart_plan_or_recover(
        &self,
        messages: &[Value],
        hard_recovery: bool,
    ) -> Result<(RecoveryPlan, LLMUsage)>;
}

#[async_trait]
impl D1Backend for D1OmniClient {
    async fn evaluate_ui_step(
        &self,
        goal: &str,
        subgoal: Option<&Subgoal>,
        hints: &str,
        recent_actions: &[String],
        ui_dsl: &str,
        candidate_map: &BTreeMap<String, String>,
        screenshot_uri: Option<&str>,
    ) -> Result<D1Response> {
        D1OmniClient::evaluate_ui_step(
            self,
            goal,
            subgoal,
            hints,
            recent_actions,
            ui_dsl,
            candidate_map,
            screenshot_uri,
        )
        .await
    }
}

#[async_trait]
impl Qwen4Backend for Qwen4Client {
    async fn fast_tool_call(&self, messages: &[Value]) -> Result<(ToolCall, LLMUsage)> {
        Qwen4Client::fast_tool_call(self, messages).await
    }

    async fn smart_plan_or_recover(
        &self,
        messages: &[Value],
        hard_recovery: bool,
    ) -> Result<(RecoveryPlan, LLMUsage)> {
        Qwen4Client::smart_plan_or_recover(self, messages, hard_recovery).await
    }
}

/// Real Wayland desktop backend combining CompositorAdapter + AtsPiExtractor + YdotoolDriver + Vision.
pub struct LiveDesktopBackend {
    compositor: Box<dyn CompositorAdapter>,
    extractor: AtsPiExtractor,
    driver: YdotoolDriver,
    killswitch: Arc<KillSwitch>,
    cfg: SkyCrashConfig,
}

impl LiveDesktopBackend {
    pub fn new(
        compositor: Box<dyn CompositorAdapter>,
        extractor: AtsPiExtractor,
        driver: YdotoolDriver,
        killswitch: Arc<KillSwitch>,
        cfg: SkyCrashConfig,
    ) -> Self {
        Self {
            compositor,
            extractor,
            driver,
            killswitch,
            cfg,
        }
    }
}

#[async_trait]
impl DesktopBackend for LiveDesktopBackend {
    async fn perceive(&self, snapshot_id: &str) -> Result<UISnapshot> {
        let win = self.compositor.get_active_window().await?;
        Ok(self.extractor.capture_snapshot(&win, snapshot_id).await)
    }

    async fn capture_vision(&self, snap: &UISnapshot) -> Result<VisionFrame> {
        capture_window_vision(&snap.window, &snap.elements, &self.cfg.vision).await
    }

    async fn execute_tool(
        &self,
        action: &ToolCall,
        snap: &UISnapshot,
        vision: Option<&VisionFrame>,
    ) -> Result<String, ActuationError> {
        match action.tool.as_str() {
            "move_mouse" => {
                if let (Some(nx), Some(ny)) = (
                    action.args.get("x").and_then(|v| v.as_i64()),
                    action.args.get("y").and_then(|v| v.as_i64()),
                ) {
                    let (sx, sy) = if let Some(frame) = vision {
                        backproject_normalized_xy(nx as i32, ny as i32, frame)
                    } else {
                        (
                            snap.window.x + ((nx as f64 / 1000.0) * snap.window.width as f64).round() as i32,
                            snap.window.y + ((ny as f64 / 1000.0) * snap.window.height as f64).round() as i32,
                        )
                    };
                    self.driver.move_absolute(sx, sy).await?;
                    Ok(format!("MOVE @ ({sx},{sy})"))
                } else {
                    Err(ActuationError::InvalidArgs("move_mouse requires (x,y)".to_string()))
                }
            }
            "click" => {
                let btn = match action.args.get("button").and_then(|v| v.as_str()) {
                    Some("right") => MouseButton::Right,
                    Some("middle") => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                let clicks = if action
                    .args
                    .get("double_click")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    2
                } else {
                    1
                };
                if let Some(eid) = action.args.get("element_id").and_then(|v| v.as_u64()) {
                    self.driver.click_element(snap, eid as u32, btn, clicks).await?;
                    Ok("OK".to_string())
                } else if let Some(url) = action.args.get("url").and_then(|v| v.as_str()) {
                    if (url.starts_with("http://") || url.starts_with("https://"))
                        && is_browser(&snap.window.app_class)
                    {
                        self.driver
                            .hotkey(&["ctrl".to_string(), "l".to_string()])
                            .await?;
                        self.driver
                            .type_text(url, &snap.window.app_class, None, None, true, true)
                            .await?;
                        Ok(format!("NAV {url}"))
                    } else {
                        Err(ActuationError::InvalidArgs(
                            "click requires element_id or (x,y); url only supported in active browser".to_string(),
                        ))
                    }
                } else if let (Some(nx), Some(ny)) = (
                    action.args.get("x").and_then(|v| v.as_i64()),
                    action.args.get("y").and_then(|v| v.as_i64()),
                ) {
                    let (sx, sy) = if let Some(frame) = vision {
                        backproject_normalized_xy(nx as i32, ny as i32, frame)
                    } else {
                        (
                            snap.window.x + ((nx as f64 / 1000.0) * snap.window.width as f64).round() as i32,
                            snap.window.y + ((ny as f64 / 1000.0) * snap.window.height as f64).round() as i32,
                        )
                    };
                    self.driver.click_xy(sx, sy, btn, clicks, None).await?;
                    Ok(format!("OK @ ({sx},{sy})"))
                } else {
                    Err(ActuationError::InvalidArgs("click requires element_id or (x,y)".to_string()))
                }
            }
            "type_text" => {
                let text = action
                    .args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ActuationError::InvalidArgs("type_text missing text".to_string()))?;
                let eid = action.args.get("element_id").and_then(|v| v.as_u64()).map(|n| n as u32);
                let clear_first = action.args.get("clear_first").and_then(|v| v.as_bool()).unwrap_or(false);
                let submit = action
                    .args
                    .get("press_enter")
                    .or_else(|| action.args.get("submit"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                self.driver
                    .type_text(text, &snap.window.app_class, Some(snap), eid, clear_first, submit)
                    .await?;
                Ok("OK".to_string())
            }
            "hotkey" => {
                let keys: Vec<String> = action
                    .args
                    .get("keys")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                self.driver.hotkey(&keys).await?;
                Ok("OK".to_string())
            }
            "scroll" => {
                let dir = match action.args.get("direction").and_then(|v| v.as_str()) {
                    Some("up") => ScrollDirection::Up,
                    Some("left") => ScrollDirection::Left,
                    Some("right") => ScrollDirection::Right,
                    _ => ScrollDirection::Down,
                };
                let amount = action.args.get("amount").and_then(|v| v.as_i64()).unwrap_or(3) as i32;
                let (cx, cy) = action
                    .args
                    .get("element_id")
                    .and_then(|v| v.as_u64())
                    .and_then(|eid| snap.get_element(eid as u32))
                    .map(|el| (el.cx, el.cy))
                    .unwrap_or((
                        snap.window.x + snap.window.width / 2,
                        snap.window.y + snap.window.height / 2,
                    ));
                self.driver.scroll(cx, cy, dir, amount).await?;
                Ok("OK".to_string())
            }
            "focus_window" => {
                let q = action
                    .args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ok = self
                    .compositor
                    .focus_window(q)
                    .await
                    .map_err(|e| ActuationError::CommandFailed(e.to_string()))?;
                Ok(if ok { "OK".to_string() } else { "NOT_FOUND".to_string() })
            }
            "launch_app" => {
                let cmd = action
                    .args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.driver.launch_app(cmd).await?;
                Ok("OK".to_string())
            }
            "wait" => {
                let ms = action
                    .args
                    .get("ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(500)
                    .clamp(50, 5000);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok("OK".to_string())
            }
            other => Err(ActuationError::InvalidArgs(format!("Unsupported tool {other:?}"))),
        }
    }

    async fn settle(
        &self,
        before: &UISnapshot,
        next_snap_id: &str,
    ) -> Result<(UISnapshot, UIDiff, u64), ActuationError> {
        let sid = next_snap_id.to_string();
        let before_clone = before.clone();
        wait_for_ui_settle(
            before,
            || {
                let sid_c = sid.clone();
                let fallback_snap = before_clone.clone();
                async move {
                    self.perceive(&sid_c)
                        .await
                        .unwrap_or(fallback_snap)
                }
            },
            &self.cfg.perception,
            &self.killswitch,
        )
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Done,
    Failed,
    Aborted,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub status: RunStatus,
    pub summary: String,
    pub steps: usize,
    pub d1_steps: usize,
    pub qwen4_fast_steps: usize,
    pub qwen4_smart_steps: usize,
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub plan_first: bool,
    pub force_vision: bool,
    pub allow_destructive: bool,
}

pub struct Orchestrator {
    cfg: SkyCrashConfig,
    desktop: Arc<dyn DesktopBackend>,
    d1: Arc<dyn D1Backend>,
    qwen4: Arc<dyn Qwen4Backend>,
    fast_model: Option<Arc<Qwen4Client>>,
    dexter: Option<Arc<DexterClient>>,
    confirm_gate: ConfirmationGate,
    killswitch: Arc<KillSwitch>,
    logger: Option<TraceLogger>,
    event_tx: Option<tokio::sync::broadcast::Sender<String>>,
}

impl Orchestrator {
    pub fn new(
        cfg: SkyCrashConfig,
        desktop: Arc<dyn DesktopBackend>,
        d1: Arc<dyn D1Backend>,
        qwen4: Arc<dyn Qwen4Backend>,
        confirm_gate: ConfirmationGate,
        killswitch: Arc<KillSwitch>,
        logger: Option<TraceLogger>,
    ) -> Self {
        let fast_model = if cfg.models.fast_model.enabled {
            Qwen4Client::new(cfg.models.fast_model.as_qwen_compat_config())
                .ok()
                .map(Arc::new)
        } else {
            None
        };
        let dexter = if cfg.models.dexter.enabled {
            DexterClient::new(cfg.models.dexter.clone())
                .ok()
                .map(Arc::new)
        } else {
            None
        };
        Self {
            cfg,
            desktop,
            d1,
            qwen4,
            fast_model,
            dexter,
            confirm_gate,
            killswitch,
            logger,
            event_tx: None,
        }
    }

    pub fn with_event_tx(mut self, tx: tokio::sync::broadcast::Sender<String>) -> Self {
        self.event_tx = Some(tx);
        self
    }

    pub async fn run(&mut self, goal: &str, opts: RunOptions) -> Result<RunResult> {
        let history = PromptHistoryBuilder::new(self.cfg.orchestrator.action_log_limit);
        let mut subgoals: Vec<Subgoal> = Vec::new();
        let mut hints = String::new();
        let mut action_log: Vec<ActionLogEntry> = Vec::new();
        let mut recent_keys: Vec<(String, String)> = Vec::new();

        let mut step = 0usize;
        let mut d1_steps = 0usize;
        let mut qwen4_fast_steps = 0usize;
        let mut qwen4_smart_steps = 0usize;
        let mut unchanged_streak = 0usize;
        let mut consecutive_s2 = 0usize;
        let mut subgoal_steps = 0usize;
        let mut dexter_move_steps = 0usize;
        let mut dexter_hud_strikes = 0usize;

        let mut snap = self.desktop.perceive("s0000").await?;
        let mut pending_vision: Option<VisionFrame> = None;

        // Initial Step-0 routing: skip upfront S2 planning when Dexter is enabled (unless plan_first),
        // and prefer fast_model (LFM3-Omni-2B) over Qwen4 when fast_model is enabled.
        if (self.dexter.is_none() || opts.plan_first)
            && should_plan_upfront(goal, &snap, opts.plan_first)
        {
            if !snap.a11y_available || snap.elements.len() < self.cfg.perception.min_elements_before_vision || opts.force_vision {
                pending_vision = self.desktop.capture_vision(&snap).await.ok();
            }
            let msgs = history.build_messages(
                QWEN4_SMART_SYSTEM_PROMPT,
                goal,
                &subgoals,
                &hints,
                &action_log,
                &snap.ui_dsl,
                pending_vision.as_ref(),
            );
            let (plan, _usage) = if let Some(ref fm) = self.fast_model {
                match fm.smart_plan_or_recover(&msgs, false).await {
                    Ok(ok) => ok,
                    Err(e) => {
                        if let Some(ref tx) = self.event_tx {
                            let _ = tx.send(
                                json!({
                                    "type": "log",
                                    "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                    "level": "WARN",
                                    "source": "LFM",
                                    "message": format!("Step-0 plan failed on fast model, falling back to Qwen4: {e}")
                                })
                                .to_string(),
                            );
                        }
                        self.qwen4.smart_plan_or_recover(&msgs, false).await?
                    }
                }
            } else {
                self.qwen4.smart_plan_or_recover(&msgs, false).await?
            };
            qwen4_smart_steps += 1;
            match plan.strategy {
                RecoveryStrategy::Complete => {
                    let mut saw_own_hud = is_self_hud_diagnosis(&plan.diagnosis);
                    if action_log.is_empty() {
                        let gl = goal.to_ascii_lowercase();
                        if ["find ", "click ", "search ", "play ", "type ", "write "]
                            .iter()
                            .any(|v| gl.contains(v))
                        {
                            saw_own_hud = true;
                        }
                    } else if goal_needs_click_nav(goal) && !has_click_win_change(&action_log) {
                        saw_own_hud = true;
                    }
                    if !saw_own_hud && done_recheck_allows(goal, &plan.diagnosis) {
                        return Ok(RunResult {
                            status: RunStatus::Done,
                            summary: plan.diagnosis,
                            steps: 0,
                            d1_steps,
                            qwen4_fast_steps,
                            qwen4_smart_steps,
                        });
                    }
                    append_hint(
                        &mut hints,
                        "Ignore the Sky Crash HUD/Console overlay — its text is the command/logs, NOT completion. Click/type in the actual app window.",
                    );
                }
                RecoveryStrategy::Abort => {
                    return Ok(RunResult {
                        status: RunStatus::Failed,
                        summary: plan.diagnosis,
                        steps: 0,
                        d1_steps,
                        qwen4_fast_steps,
                        qwen4_smart_steps,
                    });
                }
                _ => {
                    subgoals = activate_first_subgoal(plan.subgoals);
                    hints = plan.hints_for_s1;
                }
            }
            pending_vision = None;
        }

        while step < self.cfg.general.max_total_steps {
            if self.killswitch.is_triggered() {
                return Ok(RunResult {
                    status: RunStatus::Aborted,
                    summary: "Aborted by kill-switch".to_string(),
                    steps: step,
                    d1_steps,
                    qwen4_fast_steps,
                    qwen4_smart_steps,
                });
            }
            step += 1;

            let mut escalate_reason: Option<String> = None;
            let mut attach_vision = opts.force_vision;
            let mut step_vision_ms: u64 = 0;
            let mut step_ocr_ms: u64 = 0;

            // Pre-step deterministic escalation checks:
            // On empty/sparse AT-SPI2 trees (e.g. Helium/Electron/Discord), capture a screenshot
            // and run fast Tesseract OCR so visible buttons/tabs/links become clickable `UIElement`s
            // that Tier 0 `d1-omni` can pick and click directly without burning 10-20s in Tier 2!
            // When Dexter is enabled, always capture a vision frame so Dexter can act directly
            // even on browsers (like Firefox/YouTube) that expose AT-SPI2 toolbar elements!
            if self.dexter.is_some()
                || !snap.a11y_available
                || snap.elements.len() < self.cfg.perception.min_elements_before_vision
            {
                attach_vision = true;
                if pending_vision.is_none() {
                    let vt = std::time::Instant::now();
                    pending_vision = self.desktop.capture_vision(&snap).await.ok();
                    step_vision_ms = vt.elapsed().as_millis() as u64;
                }
                if self.dexter.is_none()
                    && snap.elements.len() < self.cfg.perception.min_elements_before_vision
                {
                    if let Some(ref vf) = pending_vision {
                        use base64::Engine as _;
                        if let Ok(img_bytes) =
                            base64::engine::general_purpose::STANDARD.decode(&vf.jpeg_b64)
                        {
                            let sw = vf.scaled_width.max(1) as f64;
                            let sh = vf.scaled_height.max(1) as f64;
                            let sx = (vf.logical_width as f64) / sw;
                            let sy = (vf.logical_height as f64) / sh;
                            let start_id = snap
                                .elements
                                .iter()
                                .map(|e| e.id)
                                .max()
                                .map(|m| m + 1)
                                .unwrap_or(1);
                            let ot = std::time::Instant::now();
                            if let Ok(ocr_elems) =
                                crate::perception::ocr::extract_ocr_elements_from_png(
                                    &img_bytes,
                                    sx,
                                    sy,
                                    vf.origin_x,
                                    vf.origin_y,
                                    start_id,
                                    self.cfg.models.d1_omni.max_candidates.max(24),
                                )
                                .await
                            {
                                step_ocr_ms = ot.elapsed().as_millis() as u64;
                                if !ocr_elems.is_empty() {
                                    let mut ocr_lines = String::new();
                                    for el in &ocr_elems {
                                        ocr_lines.push_str(&format!(
                                            "\n[{}] ocr_text \"{}\" @ ({},{})",
                                            el.id, el.label, el.cx, el.cy
                                        ));
                                    }
                                    snap.ui_dsl.push_str(&ocr_lines);
                                    snap.elements.extend(ocr_elems);
                                }
                            }
                        }
                    }
                }
            } else if unchanged_streak >= self.cfg.orchestrator.stuck_hash_threshold {
                let why_text = format!(
                    "Last {unchanged_streak} actions left the UI unchanged; try a different element, shortcut, or scroll."
                );
                append_hint(&mut hints, &why_text);
                escalate_reason = Some("STUCK_STATE_HASH".to_string());
                attach_vision = true;
            } else if detect_action_loop(&recent_keys, self.cfg.orchestrator.action_loop_window) {
                let last_key = recent_keys
                    .last()
                    .map(|(_, k)| k.as_str())
                    .unwrap_or("unknown");
                let why_text = format!(
                    "Action loop detected on {last_key}; do not repeat the same dead action."
                );
                append_hint(&mut hints, &why_text);
                escalate_reason = Some("ACTION_LOOP".to_string());
                attach_vision = true;
            } else if let Some(active_sg) = current_active_subgoal(&subgoals) {
                if subgoal_steps >= active_sg.max_s1_steps {
                    escalate_reason = Some("SUBGOAL_BUDGET_EXCEEDED".to_string());
                    attach_vision = true;
                }
            }

            let mut chosen_action: Option<(TierName, ToolCall, f64, LLMUsage)> = None;

            // FAST MOTOR: Dexter-1-0.8B full-speed steering + click loop (no artificial FPS cap!).
            // Skip Dexter on typing/search goals it cannot type; never let Dexter click the top-center
            // HUD/tab-close dead-zone; never let Dexter declare RunStatus::Done directly.
            if escalate_reason.is_none()
                && unchanged_streak < 2
                && dexter_move_steps < 5
                && dexter_hud_strikes < 2
            {
                if let (Some(ref dx), Some(ref vf)) = (&self.dexter, &pending_vision) {
                    let active_sg = current_active_subgoal(&subgoals);
                    let instr = active_sg
                        .map(|s| s.description.as_str())
                        .unwrap_or(goal);
                    let typed_already = action_log
                        .iter()
                        .any(|e| e.action_summary.starts_with("type_text(") || e.result.starts_with("NAV "));
                    if dexter_can_handle(instr) || typed_already {
                        match dx.predict_action(instr, vf).await {
                            Ok((DexterDecision::Done { .. }, ms)) => {
                                if let Some(ref tx) = self.event_tx {
                                    let _ = tx.send(
                                        json!({
                                            "type": "log",
                                            "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                            "level": "INFO",
                                            "source": "DEXTER",
                                            "message": format!("Dexter reported done ({ms}ms); verifying via planner")
                                        })
                                        .to_string(),
                                    );
                                }
                                if !action_log.is_empty() {
                                    escalate_reason = Some("DEXTER_DONE_VERIFY".to_string());
                                    attach_vision = true;
                                }
                            }
                            Ok((dec, ms)) => {
                                if let Some(tc) = dx.to_tool_call(&dec, vf) {
                                    if is_in_top_hud_deadzone(&tc) {
                                        dexter_hud_strikes += 1;
                                        if let Some(ref tx) = self.event_tx {
                                            let _ = tx.send(
                                                json!({
                                                    "type": "log",
                                                    "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                                    "level": "WARN",
                                                    "source": "DEXTER",
                                                    "message": format!("Blocked top-center HUD/tab-close click (strike {dexter_hud_strikes}/2, {ms}ms): {}({}) — falling through to d1/LFM", tc.tool, tc.args)
                                                })
                                                .to_string(),
                                            );
                                        }
                                        // Fall through cleanly to d1-omni / LFM3-Omni instead of tripping the S2 circuit breaker!
                                    } else {
                                        if tc.tool == "move_mouse" {
                                            dexter_move_steps += 1;
                                        } else {
                                            dexter_move_steps = 0;
                                        }
                                        if let Some(ref tx) = self.event_tx {
                                            let _ = tx.send(
                                                json!({
                                                    "type": "log",
                                                    "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                                    "level": "INFO",
                                                    "source": "DEXTER",
                                                    "message": format!("Step {step} Dexter ({ms}ms): {}({})", tc.tool, tc.args)
                                                })
                                                .to_string(),
                                            );
                                        }
                                        d1_steps += 1;
                                        chosen_action = Some((
                                            TierName::D1Omni,
                                            tc,
                                            0.0,
                                            LLMUsage {
                                                prompt_tokens: 0,
                                                cached_tokens: 0,
                                                completion_tokens: 0,
                                                latency_ms: ms,
                                            },
                                        ));
                                    }
                                } else if let Some(ref tx) = self.event_tx {
                                    let _ = tx.send(
                                        json!({
                                            "type": "log",
                                            "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                            "level": "WARN",
                                            "source": "DEXTER",
                                            "message": format!("Dexter returned low-conf/empty ({ms}ms): {dec:?}")
                                        })
                                        .to_string(),
                                    );
                                }
                            }
                            Err(e) => {
                                if let Some(ref tx) = self.event_tx {
                                    let _ = tx.send(
                                        json!({
                                            "type": "log",
                                            "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                            "level": "WARN",
                                            "source": "DEXTER",
                                            "message": format!("Dexter step failed, falling back: {e}")
                                        })
                                        .to_string(),
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // TIER 0: d1-omni-600M single-forward-pass reflex
            if chosen_action.is_none() && escalate_reason.is_none() {
                let active_sg = current_active_subgoal(&subgoals);
                let query = format!(
                    "{} {} {}",
                    active_sg.map(|s| s.description.as_str()).unwrap_or(""),
                    hints,
                    goal
                );
                let cands = select_top_candidates(
                    &snap.elements,
                    &query,
                    self.cfg.models.d1_omni.max_candidates,
                );
                let recent_strs: Vec<String> = action_log
                    .iter()
                    .rev()
                    .take(5)
                    .rev()
                    .map(|e| format!("{}|{}|{}", e.step, e.action_summary, e.diff_summary))
                    .collect();

                if let Ok(d1_resp) = self
                    .d1
                    .evaluate_ui_step(
                        goal,
                        active_sg,
                        &hints,
                        &recent_strs,
                        &snap.ui_dsl,
                        &cands,
                        pending_vision.as_ref().map(|v| v.data_uri.as_str()),
                    )
                    .await
                {
                    d1_steps += 1;
                    let d1_usage = LLMUsage {
                        prompt_tokens: d1_resp.input_tokens,
                        cached_tokens: 0,
                        completion_tokens: 0,
                        latency_ms: d1_resp.latency_ms,
                    };
                    match interpret_d1_decision(&d1_resp, &self.cfg.models.d1_omni) {
                        D1RouteDecision::SubgoalDone => {
                            subgoal_steps = 0;
                            consecutive_s2 = 0;
                            if advance_subgoal(&mut subgoals) {
                                continue;
                            } else {
                                return Ok(RunResult {
                                    status: RunStatus::Done,
                                    summary: "All subgoals completed (verified by d1-omni)".to_string(),
                                    steps: step,
                                    d1_steps,
                                    qwen4_fast_steps,
                                    qwen4_smart_steps,
                                });
                            }
                        }
                        D1RouteDecision::Done => {
                            return Ok(RunResult {
                                status: RunStatus::Done,
                                summary: "Goal completed (verified by d1-omni)".to_string(),
                                steps: step,
                                d1_steps,
                                qwen4_fast_steps,
                                qwen4_smart_steps,
                            });
                        }
                        D1RouteDecision::ClickCandidate {
                            element_id,
                            destructive_prob,
                            ..
                        } => {
                            chosen_action = Some((
                                TierName::D1Omni,
                                ToolCall {
                                    tool: "click".to_string(),
                                    args: json!({"element_id": element_id, "button": "left"}),
                                },
                                destructive_prob,
                                d1_usage,
                            ));
                        }
                        D1RouteDecision::ScrollDown { destructive_prob } => {
                            chosen_action = Some((
                                TierName::D1Omni,
                                ToolCall {
                                    tool: "scroll".to_string(),
                                    args: json!({"direction": "down", "amount": 5}),
                                },
                                destructive_prob,
                                d1_usage,
                            ));
                        }
                        D1RouteDecision::ScrollUp { destructive_prob } => {
                            chosen_action = Some((
                                TierName::D1Omni,
                                ToolCall {
                                    tool: "scroll".to_string(),
                                    args: json!({"direction": "up", "amount": 5}),
                                },
                                destructive_prob,
                                d1_usage,
                            ));
                        }
                        D1RouteDecision::PressEnter { destructive_prob } => {
                            chosen_action = Some((
                                TierName::D1Omni,
                                ToolCall {
                                    tool: "hotkey".to_string(),
                                    args: json!({"keys": ["Return"]}),
                                },
                                destructive_prob,
                                d1_usage,
                            ));
                        }
                        D1RouteDecision::NextTab { destructive_prob } => {
                            chosen_action = Some((
                                TierName::D1Omni,
                                ToolCall {
                                    tool: "hotkey".to_string(),
                                    args: json!({"keys": ["ctrl", "Tab"]}),
                                },
                                destructive_prob,
                                d1_usage,
                            ));
                        }
                        D1RouteDecision::NeedGeneration { destructive_prob } => {
                            // TIER 1: Qwen4 fast generative tool call
                            let msgs = history.build_messages(
                                QWEN4_FAST_SYSTEM_PROMPT,
                                goal,
                                &subgoals,
                                &hints,
                                &action_log,
                                &snap.ui_dsl,
                                None,
                            );
                            // TIER 1: Optional tiny fast model first (e.g. LFM 1.7B / Qwen3-1.7B),
                            // falling back cleanly to Qwen4 fast_tool_call if disabled or unavailable.
                            let t1_res = if let Some(ref fm) = self.fast_model {
                                match fm.fast_tool_call(&msgs).await {
                                    Ok(ok) => Ok(ok),
                                    Err(e) => {
                                        if let Some(ref tx) = self.event_tx {
                                            let _ = tx.send(
                                                json!({
                                                    "type": "log",
                                                    "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                                    "level": "WARN",
                                                    "source": "LFM",
                                                    "message": format!("Fast model failed, falling back to Qwen4: {e}")
                                                })
                                                .to_string(),
                                            );
                                        }
                                        self.qwen4.fast_tool_call(&msgs).await
                                    }
                                }
                            } else {
                                self.qwen4.fast_tool_call(&msgs).await
                            };
                            match t1_res {
                                Ok((tc, usage)) => {
                                    qwen4_fast_steps += 1;
                                    match tc.tool.as_str() {
                                        "done" => {
                                            let sum = tc
                                                .args
                                                .get("summary")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("Done")
                                                .to_string();
                                            if done_recheck_allows(goal, &sum) {
                                                return Ok(RunResult {
                                                    status: RunStatus::Done,
                                                    summary: sum,
                                                    steps: step,
                                                    d1_steps,
                                                    qwen4_fast_steps,
                                                    qwen4_smart_steps,
                                                });
                                            }
                                            append_hint(
                                                &mut hints,
                                                "Search results are not completion; open the requested item/page before finishing.",
                                            );
                                            escalate_reason = Some("PREMATURE_DONE_RECHECK".to_string());
                                            attach_vision = true;
                                        }
                                        "fail" => {
                                            let reason = tc
                                                .args
                                                .get("reason")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("Failed")
                                                .to_string();
                                            return Ok(RunResult {
                                                status: RunStatus::Failed,
                                                summary: reason,
                                                steps: step,
                                                d1_steps,
                                                qwen4_fast_steps,
                                                qwen4_smart_steps,
                                            });
                                        }
                                        "subgoal_complete" => {
                                            subgoal_steps = 0;
                                            consecutive_s2 = 0;
                                            if advance_subgoal(&mut subgoals) {
                                                continue;
                                            }
                                            return Ok(RunResult {
                                                status: RunStatus::Done,
                                                summary: "All subgoals completed".to_string(),
                                                steps: step,
                                                d1_steps,
                                                qwen4_fast_steps,
                                                qwen4_smart_steps,
                                            });
                                        }
                                        "request_vision" => {
                                            escalate_reason = Some("REQUEST_VISION".to_string());
                                            attach_vision = true;
                                        }
                                        "escalate_to_system2" => {
                                            escalate_reason = Some("EXPLICIT_ESCALATE".to_string());
                                            attach_vision = true;
                                        }
                                        _ => {
                                            chosen_action = Some((
                                                TierName::Qwen4Fast,
                                                tc,
                                                destructive_prob,
                                                usage,
                                            ));
                                        }
                                    }
                                }
                                Err(e) => {
                                    escalate_reason = Some(format!("TIER1_ERROR: {e}"));
                                }
                            }
                        }
                        D1RouteDecision::NeedVision => {
                            escalate_reason = Some("D1_NEED_VISION".to_string());
                            attach_vision = true;
                        }
                        D1RouteDecision::EscalateS2 { reason } => {
                            escalate_reason = Some(reason);
                            attach_vision = snap.truncated;
                        }
                    }
                } else {
                    escalate_reason = Some("D1_UNREACHABLE".to_string());
                }
            }

            // TIER 2: Qwen4 smart recovery / visual grounding
            if let Some(reason) = escalate_reason.clone() {
                consecutive_s2 += 1;
                if consecutive_s2 >= self.cfg.orchestrator.max_consecutive_s2_escalations {
                    return Ok(RunResult {
                        status: RunStatus::Failed,
                        summary: format!(
                            "Circuit breaker tripped after {} consecutive S2 escalations (last: {reason})",
                            consecutive_s2
                        ),
                        steps: step,
                        d1_steps,
                        qwen4_fast_steps,
                        qwen4_smart_steps,
                    });
                }
                let hard_recovery = consecutive_s2 >= 3;
                if (attach_vision || hard_recovery) && pending_vision.is_none() {
                    let vt = std::time::Instant::now();
                    pending_vision = self.desktop.capture_vision(&snap).await.ok();
                    step_vision_ms = step_vision_ms.saturating_add(vt.elapsed().as_millis() as u64);
                }
                let msgs = history.build_messages(
                    QWEN4_SMART_SYSTEM_PROMPT,
                    goal,
                    &subgoals,
                    &hints,
                    &action_log,
                    &snap.ui_dsl,
                    pending_vision.as_ref(),
                );
                let (plan, usage) = if let Some(ref fm) = self.fast_model {
                    match fm.smart_plan_or_recover(&msgs, hard_recovery).await {
                        Ok(ok) => ok,
                        Err(e) => {
                            if let Some(ref tx) = self.event_tx {
                                let _ = tx.send(
                                    json!({
                                        "type": "log",
                                        "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                                        "level": "WARN",
                                        "source": "LFM",
                                        "message": format!("Tier-2 recovery failed on fast model, falling back to Qwen4: {e}")
                                    })
                                    .to_string(),
                                );
                            }
                            self.qwen4.smart_plan_or_recover(&msgs, hard_recovery).await?
                        }
                    }
                } else {
                    self.qwen4.smart_plan_or_recover(&msgs, hard_recovery).await?
                };
                qwen4_smart_steps += 1;
                let tier = if hard_recovery {
                    TierName::Qwen4Xhigh
                } else {
                    TierName::Qwen4Smart
                };

                match plan.strategy {
                    RecoveryStrategy::Complete => {
                        let mut saw_own_hud = is_self_hud_diagnosis(&plan.diagnosis);
                        if action_log.is_empty() {
                            let gl = goal.to_ascii_lowercase();
                            if ["find ", "click ", "search ", "play ", "type ", "write "]
                                .iter()
                                .any(|v| gl.contains(v))
                            {
                                saw_own_hud = true;
                            }
                        } else {
                            let gl = goal.to_ascii_lowercase();
                            let needs_type = gl.contains("search ") || gl.contains("find ") || gl.contains("type ");
                            let did_real_nav = action_log.iter().any(|e| {
                                !e.result.starts_with("ERR:")
                                    && (e.action_summary.starts_with("type_text(")
                                        || e.result.starts_with("NAV "))
                            });
                            if needs_type && !did_real_nav {
                                saw_own_hud = true;
                            } else if goal_needs_click_nav(goal) && !has_click_win_change(&action_log) {
                                saw_own_hud = true;
                            }
                        }
                        if !saw_own_hud && done_recheck_allows(goal, &plan.diagnosis) {
                            return Ok(RunResult {
                                status: RunStatus::Done,
                                summary: plan.diagnosis,
                                steps: step,
                                d1_steps,
                                qwen4_fast_steps,
                                qwen4_smart_steps,
                            });
                        }
                        append_hint(
                            &mut hints,
                            "Ignore the Sky Crash HUD/Console overlay — its text is the command/logs, NOT completion. Click/type in the actual app window.",
                        );
                        pending_vision = None;
                        continue;
                    }
                    RecoveryStrategy::Abort => {
                        return Ok(RunResult {
                            status: RunStatus::Failed,
                            summary: plan.diagnosis,
                            steps: step,
                            d1_steps,
                            qwen4_fast_steps,
                            qwen4_smart_steps,
                        });
                    }
                    RecoveryStrategy::DelegateS1 => {
                        if !plan.subgoals.is_empty() {
                            subgoals = activate_first_subgoal(plan.subgoals);
                        }
                        hints = plan.hints_for_s1;
                        unchanged_streak = 0;
                        recent_keys.clear();
                        pending_vision = None;
                        continue;
                    }
                    RecoveryStrategy::ExecuteOneThenS1 => {
                        if !plan.subgoals.is_empty() {
                            subgoals = activate_first_subgoal(plan.subgoals);
                        }
                        hints = plan.hints_for_s1;
                        if let Some(override_act) = plan.override_action {
                            chosen_action = Some((tier, override_act, 0.0, usage));
                        } else {
                            pending_vision = None;
                            continue;
                        }
                    }
                }
            }

            let Some((tier, action, d1_destr_prob, usage)) = chosen_action else {
                continue;
            };

            // Safety gate & confirmation
            let (risk, risk_reason) = classify_risk(
                &action,
                &snap,
                &self.cfg.security,
                d1_destr_prob,
                self.cfg.models.d1_omni.destructive_threshold,
                opts.allow_destructive,
            );
            // Deterministic guard: never reopen a browser window when a browser is already active.
            if action.tool == "launch_app" {
                let cmd = action
                    .args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if is_browser(cmd) && is_browser(&snap.window.app_class) {
                    append_hint(
                        &mut hints,
                        "Browser is already active — do NOT call launch_app; interact directly with the current screen.",
                    );
                    action_log.push(ActionLogEntry {
                        step,
                        tier,
                        action_summary: format!("{}({})", action.tool, action.args),
                        result: "SKIPPED_BROWSER_ALREADY_OPEN".to_string(),
                        diff_summary: "ui=UNCHANGED".to_string(),
                    });
                    unchanged_streak += 1;
                    continue;
                }
            }

            let act_summary = format!("{}({})", action.tool, action.args);
            if risk == RiskLevel::Blocked {
                action_log.push(ActionLogEntry {
                    step,
                    tier,
                    action_summary: act_summary,
                    result: format!("POLICY_BLOCKED: {risk_reason}"),
                    diff_summary: "ui=UNCHANGED".to_string(),
                });
                unchanged_streak += 1;
                pending_vision = None;
                continue;
            }
            let (approved, abort_run) = self
                .confirm_gate
                .confirm(risk, &act_summary, &risk_reason)
                .await?;
            if abort_run {
                return Ok(RunResult {
                    status: RunStatus::Aborted,
                    summary: "Aborted during confirmation prompt".to_string(),
                    steps: step,
                    d1_steps,
                    qwen4_fast_steps,
                    qwen4_smart_steps,
                });
            }
            if !approved {
                action_log.push(ActionLogEntry {
                    step,
                    tier,
                    action_summary: act_summary,
                    result: "DENIED_BY_USER".to_string(),
                    diff_summary: "ui=UNCHANGED".to_string(),
                });
                unchanged_streak += 1;
                pending_vision = None;
                continue;
            }

            // Actuate + Settle
            let act_started = Instant::now();
            let exec_res = self
                .desktop
                .execute_tool(&action, &snap, pending_vision.as_ref())
                .await;
            let act_ms = act_started.elapsed().as_millis() as u64;
            let vision_used = pending_vision.is_some();
            pending_vision = None;

            let (result_str, next_snap, diff, settle_ms) = match exec_res {
                Ok(ok_str) => {
                    let next_id = format!("s{step:04}");
                    match self.desktop.settle(&snap, &next_id).await {
                        Ok((ns, d, sms)) => (ok_str, ns, d, sms),
                        Err(ActuationError::AbortedByUser) => {
                            return Ok(RunResult {
                                status: RunStatus::Aborted,
                                summary: "Aborted by kill-switch during settle".to_string(),
                                steps: step,
                                d1_steps,
                                qwen4_fast_steps,
                                qwen4_smart_steps,
                            });
                        }
                        Err(e) => (
                            format!("SETTLE_ERR: {e}"),
                            snap.clone(),
                            UIDiff {
                                changed: false,
                                window_changed: false,
                                added_count: 0,
                                removed_count: 0,
                                value_changed_count: 0,
                            },
                            0,
                        ),
                    }
                }
                Err(ActuationError::AbortedByUser) => {
                    return Ok(RunResult {
                        status: RunStatus::Aborted,
                        summary: "Aborted by kill-switch".to_string(),
                        steps: step,
                        d1_steps,
                        qwen4_fast_steps,
                        qwen4_smart_steps,
                    });
                }
                Err(e) => (
                    format!("ERR: {e}"),
                    snap.clone(),
                    UIDiff {
                        changed: false,
                        window_changed: false,
                        added_count: 0,
                        removed_count: 0,
                        value_changed_count: 0,
                    },
                    0,
                ),
            };

            if diff.changed {
                unchanged_streak = 0;
                consecutive_s2 = 0;
            } else if action.tool != "move_mouse" {
                unchanged_streak += 1;
            }
            subgoal_steps += 1;

            recent_keys.push((
                action.tool.clone(),
                canonical_action_key(&action.tool, &action.args.to_string()),
            ));
            if let Some(ref tx) = self.event_tx {
                let tps = if usage.latency_ms > 0 && usage.completion_tokens > 0 {
                    (usage.completion_tokens as f64) / (usage.latency_ms as f64 / 1000.0)
                } else {
                    0.0
                };
                let _ = tx.send(
                    json!({
                        "type": "step",
                        "step": step,
                        "tier": tier,
                        "action_summary": act_summary,
                        "result": result_str,
                        "diff_summary": diff.to_compact_string(),
                        "infer_ms": usage.latency_ms,
                        "cached_tokens": usage.cached_tokens,
                        "prompt_tokens": usage.prompt_tokens,
                        "completion_tokens": usage.completion_tokens,
                        "tok_per_s": tps,
                        "vision_ms": step_vision_ms,
                        "ocr_ms": step_ocr_ms,
                        "act_ms": act_ms,
                        "settle_ms": settle_ms,
                        "vision_used": vision_used
                    })
                    .to_string(),
                );
                let _ = tx.send(
                    json!({
                        "type": "log",
                        "ts": chrono::Local::now().format("%H:%M:%S").to_string(),
                        "level": "INFO",
                        "source": "PERF",
                        "message": format!(
                            "Step {step} [{tier:?}] infer={}ms (prompt={}tok, cached={}tok, out={}tok, {:.1} tok/s) · vision={}ms · ocr={}ms · act={}ms · settle={}ms · {}",
                            usage.latency_ms,
                            usage.prompt_tokens,
                            usage.cached_tokens,
                            usage.completion_tokens,
                            tps,
                            step_vision_ms,
                            step_ocr_ms,
                            act_ms,
                            settle_ms,
                            act_summary
                        )
                    })
                    .to_string(),
                );
            }
            action_log.push(ActionLogEntry {
                step,
                tier,
                action_summary: act_summary,
                result: result_str.clone(),
                diff_summary: diff.to_compact_string(),
            });

            if let Some(ref mut logger) = self.logger {
                let ts_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let _ = logger.log_step(&TraceRecord {
                    run_id: logger.run_id().to_string(),
                    step,
                    ts_ms,
                    tier,
                    prompt_tokens: usage.prompt_tokens,
                    cached_tokens: usage.cached_tokens,
                    completion_tokens: usage.completion_tokens,
                    perceive_ms: snap.extract_ms,
                    infer_ms: usage.latency_ms,
                    act_ms,
                    settle_ms,
                    ui_hash_before: snap.ui_hash.clone(),
                    ui_hash_after: next_snap.ui_hash.clone(),
                    ui_changed: diff.changed,
                    vision_used,
                    action: redact_action_for_log(&action, &snap),
                    risk,
                    result: result_str,
                    escalation_reason: escalate_reason,
                });
            }

            snap = next_snap;
        }

        Ok(RunResult {
            status: RunStatus::Failed,
            summary: format!("Reached max_total_steps ({})", self.cfg.general.max_total_steps),
            steps: step,
            d1_steps,
            qwen4_fast_steps,
            qwen4_smart_steps,
        })
    }
}

fn append_hint(hints: &mut String, note: &str) {
    if hints.contains(note) {
        return;
    }
    if !hints.is_empty() {
        hints.push(' ');
    }
    hints.push_str(note);
}

/// Returns `true` if a diagnosis text is citing Sky Crash's own HUD/Console/logs
/// rather than the actual target application.
pub fn is_self_hud_diagnosis(diag: &str) -> bool {
    let lower = diag.to_ascii_lowercase();
    [
        "sky crash",
        "dropdown",
        "working on it",
        "opening it",
        "qwen4",
        "d1omni",
        "d1-omni",
        "dexter",
        "lfm",
        "perf",
        "infer=",
        "tok/s",
        "cached=",
        "console",
        "hud",
    ]
    .iter()
    .any(|tok| lower.contains(tok))
}

/// Returns `true` for short visual click/scroll instructions Dexter-1 can handle directly;
/// returns `false` for typing/search/navigation tasks that require a text/LLM actor first.
pub fn dexter_can_handle(instr: &str) -> bool {
    let lower = instr.to_ascii_lowercase();
    ![
        "search ",
        "type ",
        "enter ",
        "write ",
        "paste ",
        "fill ",
        "under ",
        "navigate ",
        "filter ",
        "press ",
        "models under",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Guard against Dexter clicking inside the top-center Sky Crash HUD pill / browser tab-close strip
/// (`x` in `[340..660]`, `y <= 55` in `[0..1000]` normalized coordinates).
pub fn is_in_top_hud_deadzone(tc: &ToolCall) -> bool {
    if tc.tool != "click" && tc.tool != "move_mouse" {
        return false;
    }
    let (Some(x), Some(y)) = (
        tc.args.get("x").and_then(|v| v.as_i64()),
        tc.args.get("y").and_then(|v| v.as_i64()),
    ) else {
        return false;
    };
    y <= 55 && (340..=660).contains(&x)
}

fn goal_needs_click_nav(goal: &str) -> bool {
    let gl = goal.to_ascii_lowercase();
    gl.contains("click ") || gl.contains("first video")
}

fn has_click_win_change(action_log: &[ActionLogEntry]) -> bool {
    action_log.iter().any(|e| {
        !e.result.starts_with("ERR:")
            && e.diff_summary.contains("win")
            && e.action_summary.starts_with("click(")
    })
}

fn done_recheck_allows(goal: &str, summary: &str) -> bool {
    let goal_lower = goal.trim_start().to_lowercase();
    let is_nav_or_find = ["search", "find", "open", "show me", "go to", "play", "watch", "click"]
        .iter()
        .any(|prefix| goal_lower.starts_with(prefix));
    if !is_nav_or_find {
        return true;
    }
    let sum_lower = summary.to_lowercase();
    if sum_lower.contains("results")
        && !sum_lower.contains("opened")
        && !sum_lower.contains("loaded")
    {
        return false;
    }
    true
}

fn current_active_subgoal(subgoals: &[Subgoal]) -> Option<&Subgoal> {
    subgoals
        .iter()
        .find(|s| s.status == SubgoalStatus::Active)
        .or_else(|| subgoals.iter().find(|s| s.status == SubgoalStatus::Pending))
}

fn activate_first_subgoal(mut subgoals: Vec<Subgoal>) -> Vec<Subgoal> {
    if let Some(first) = subgoals.iter_mut().find(|s| s.status != SubgoalStatus::Done) {
        first.status = SubgoalStatus::Active;
    }
    subgoals
}

fn advance_subgoal(subgoals: &mut [Subgoal]) -> bool {
    if let Some(active) = subgoals.iter_mut().find(|s| s.status == SubgoalStatus::Active) {
        active.status = SubgoalStatus::Done;
    }
    if let Some(next) = subgoals.iter_mut().find(|s| s.status == SubgoalStatus::Pending) {
        next.status = SubgoalStatus::Active;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CompositorType, D1Answer, UIElement, WindowInfo};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fake_snap(hash: &str) -> UISnapshot {
        UISnapshot {
            snapshot_id: "s0".to_string(),
            window: WindowInfo {
                compositor: CompositorType::Hyprland,
                window_id: "0x1".to_string(),
                pid: 1,
                app_class: "firefox".to_string(),
                title: "Browser".to_string(),
                x: 0,
                y: 0,
                width: 1200,
                height: 800,
                scale: 1.0,
                monitor_name: "DP-1".to_string(),
                monitor_x: 0,
                monitor_y: 0,
                monitor_width: 1920,
                monitor_height: 1080,
                is_fullscreen: false,
            },
            elements: vec![
                UIElement {
                    id: 1,
                    role: "btn".to_string(),
                    label: "Settings".to_string(),
                    value: None,
                    x: 10,
                    y: 10,
                    width: 80,
                    height: 30,
                    cx: 50,
                    cy: 25,
                    flags: vec![],
                },
                UIElement {
                    id: 2,
                    role: "btn".to_string(),
                    label: "Help".to_string(),
                    value: None,
                    x: 100,
                    y: 10,
                    width: 80,
                    height: 30,
                    cx: 140,
                    cy: 25,
                    flags: vec![],
                },
                UIElement {
                    id: 3,
                    role: "btn".to_string(),
                    label: "Close".to_string(),
                    value: None,
                    x: 200,
                    y: 10,
                    width: 80,
                    height: 30,
                    cx: 240,
                    cy: 25,
                    flags: vec![],
                },
            ],
            context: vec![],
            ui_dsl: "1|btn|\"Settings\"|@50,25\n".to_string(),
            ui_hash: hash.to_string(),
            truncated: false,
            a11y_available: true,
            coord_space: "desktop_global".to_string(),
            extract_ms: 5,
        }
    }

    struct FakeDesktop {
        changes_ui: bool,
    }

    #[async_trait]
    impl DesktopBackend for FakeDesktop {
        async fn perceive(&self, _sid: &str) -> Result<UISnapshot> {
            Ok(fake_snap("hash_0001"))
        }
        async fn capture_vision(&self, _snap: &UISnapshot) -> Result<VisionFrame> {
            Ok(VisionFrame {
                jpeg_b64: "AA==".to_string(),
                data_uri: "data:image/jpeg;base64,AA==".to_string(),
                orig_width: 800,
                orig_height: 600,
                scaled_width: 800,
                scaled_height: 600,
                origin_x: 0,
                origin_y: 0,
                logical_width: 800,
                logical_height: 600,
                capture_ms: 10,
            })
        }
        async fn execute_tool(
            &self,
            _action: &ToolCall,
            _snap: &UISnapshot,
            _vision: Option<&VisionFrame>,
        ) -> Result<String, ActuationError> {
            Ok("OK".to_string())
        }
        async fn settle(
            &self,
            before: &UISnapshot,
            _next_snap_id: &str,
        ) -> Result<(UISnapshot, UIDiff, u64), ActuationError> {
            if self.changes_ui {
                let next = fake_snap("hash_0002");
                Ok((
                    next,
                    UIDiff {
                        changed: true,
                        window_changed: false,
                        added_count: 1,
                        removed_count: 0,
                        value_changed_count: 0,
                    },
                    20,
                ))
            } else {
                Ok((
                    before.clone(),
                    UIDiff {
                        changed: false,
                        window_changed: false,
                        added_count: 0,
                        removed_count: 0,
                        value_changed_count: 0,
                    },
                    20,
                ))
            }
        }
    }

    struct FastD1Fake {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl D1Backend for FastD1Fake {
        async fn evaluate_ui_step(
            &self,
            _goal: &str,
            _subgoal: Option<&Subgoal>,
            _hints: &str,
            _recent: &[String],
            _ui_dsl: &str,
            _cands: &BTreeMap<String, String>,
            _uri: Option<&str>,
        ) -> Result<D1Response> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let mut answers = HashMap::new();
            if n == 0 {
                answers.insert(
                    "subgoal_done".to_string(),
                    D1Answer { kind: "noul".to_string(), noul: Some(0.05), choice: None, probabilities: HashMap::new(), score: None },
                );
                answers.insert(
                    "next_mode".to_string(),
                    D1Answer { kind: "choice".to_string(), noul: None, choice: Some("click_candidate".to_string()), probabilities: HashMap::from([("click_candidate".to_string(), 0.95)]), score: None },
                );
                answers.insert(
                    "target_element".to_string(),
                    D1Answer { kind: "choice".to_string(), noul: None, choice: Some("id_1".to_string()), probabilities: HashMap::from([("id_1".to_string(), 0.92)]), score: None },
                );
                answers.insert(
                    "is_destructive".to_string(),
                    D1Answer { kind: "noul".to_string(), noul: Some(0.01), choice: None, probabilities: HashMap::new(), score: None },
                );
            } else {
                answers.insert(
                    "subgoal_done".to_string(),
                    D1Answer { kind: "noul".to_string(), noul: Some(0.96), choice: None, probabilities: HashMap::new(), score: None },
                );
            }
            Ok(D1Response {
                model: "d1-omni-600m".to_string(),
                answers,
                input_tokens: 80,
                output_tokens: 0,
                latency_ms: 35,
            })
        }
    }

    struct UnusedQwen4;

    #[async_trait]
    impl Qwen4Backend for UnusedQwen4 {
        async fn fast_tool_call(&self, _messages: &[Value]) -> Result<(ToolCall, LLMUsage)> {
            unreachable!("Qwen4 fast should not be called on pure d1-omni click path")
        }
        async fn smart_plan_or_recover(
            &self,
            _messages: &[Value],
            _hard: bool,
        ) -> Result<(RecoveryPlan, LLMUsage)> {
            Ok((
                RecoveryPlan {
                    diagnosis: "Retry".to_string(),
                    strategy: RecoveryStrategy::DelegateS1,
                    override_action: None,
                    subgoals: vec![],
                    hints_for_s1: String::new(),
                },
                LLMUsage::default(),
            ))
        }
    }

    #[tokio::test]
    async fn fast_d1_path_completes_with_zero_qwen4_calls() {
        let mut cfg = SkyCrashConfig::default();
        cfg.security.policy = "auto".to_string();
        let ks = Arc::new(KillSwitch::with_sentinel_path(std::path::PathBuf::from(
            "/tmp/nonexistent_sky_fsm_test",
        )));
        let mut orch = Orchestrator::new(
            cfg.clone(),
            Arc::new(FakeDesktop { changes_ui: true }),
            Arc::new(FastD1Fake { calls: AtomicUsize::new(0) }),
            Arc::new(UnusedQwen4),
            ConfirmationGate::new(cfg.security, None),
            ks,
            None,
        );
        let res = orch.run("Click Settings", RunOptions::default()).await.unwrap();
        assert_eq!(res.status, RunStatus::Done);
        assert_eq!(res.d1_steps, 2);
        assert_eq!(res.qwen4_fast_steps, 0);
        assert_eq!(res.qwen4_smart_steps, 0);
    }

    #[test]
    fn done_recheck_rejects_search_results_only_for_find_open_goals() {
        assert!(!done_recheck_allows(
            "Find the Rust book",
            "Search results are shown"
        ));
        assert!(!done_recheck_allows(
            "open the settings page",
            "Displayed results for settings"
        ));
        assert!(done_recheck_allows(
            "Find the Rust book",
            "Opened the requested result from search results"
        ));
        assert!(done_recheck_allows(
            "Show me the docs",
            "Documentation page loaded"
        ));
        assert!(done_recheck_allows(
            "Summarize this email",
            "Search results summarized"
        ));
    }

    #[test]
    fn guards_against_self_hud_dexter_typing_and_top_deadzone() {
        assert!(is_self_hud_diagnosis("Qwen4Smart is listed"));
        assert!(is_self_hud_diagnosis("Working on it. shown in HUD"));
        assert!(!is_self_hud_diagnosis("Video playback started in browser"));

        assert!(!dexter_can_handle("search for models under 3 billion parameters"));
        assert!(!dexter_can_handle("type hello world"));
        assert!(dexter_can_handle("Click on Egg Dog"));

        let bad_click = ToolCall {
            tool: "click".to_string(),
            args: json!({"x": 511, "y": 24}),
        };
        assert!(is_in_top_hud_deadzone(&bad_click));
        let ok_click = ToolCall {
            tool: "click".to_string(),
            args: json!({"x": 320, "y": 420}),
        };
        assert!(!is_in_top_hud_deadzone(&ok_click));
    }
}
