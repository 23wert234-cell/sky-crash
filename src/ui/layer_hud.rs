//! Native Wayland `zwlr_layer_shell_v1` matte carbon-fiber floating HUD.
//!
//! Renders directly to a per-pixel transparent ARGB8888 `LAYER_OVERLAY` surface anchored
//! top-center on Hyprland / HyDE / KDE Plasma 6 — zero browser window, zero window border,
//! zero tiling, zero `hyprland.conf` window rules required.

use crate::ui::wayland_proto::{
    evdev_to_char, LayerShellClient, WaylandEvent, BTN_LEFT, BTN_RIGHT, KB_INTERACTIVITY_NONE,
    KB_INTERACTIVITY_ON_DEMAND,
};
use anyhow::Result;
use fontdue::{Font, FontSettings};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};

pub const LAYER_HUD_WIDTH: u32 = 580;
pub const LAYER_HUD_COMPACT_H: u32 = 64;
pub const LAYER_HUD_NOTCH_W: u32 = 280;
pub const LAYER_HUD_NOTCH_H: u32 = 10;
pub const LAYER_HUD_DRAWER_H: u32 = 228;
pub const LAYER_HUD_CONFIRM_H: u32 = 158;
pub const LAYER_HUD_TOP_MARGIN: i32 = 6;

/// Commands sent from the native Wayland HUD thread into the async Sky Crash runtime.
#[derive(Debug, Clone)]
pub enum HudCommand {
    RunGoal { goal: String, vision: bool },
    ListenVoice { vision: bool },
    StopListening,
    SetMuted(bool),
    Stop,
    OpenConsole,
    Confirm { approved: bool, abort_run: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudVisualMode {
    Idle,
    Listening,
    Speaking,
    RunningD1,
    RunningFast,
    RunningSmart,
    Confirming,
    Done,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitZone {
    None,
    Meter,
    Input,
    Mic,
    Vision,
    Stop,
    Console,
    Close,
    ConfirmAllow,
    ConfirmStop,
}

#[derive(Debug, Clone)]
struct StepLine {
    badge: String,
    text: String,
    latency_ms: Option<u64>,
    is_warn: bool,
    is_ok: bool,
    is_purple: bool,
}

#[derive(Debug, Clone)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

// Logical layout rectangles (580 x 64 compact pill)
const R_METER: Rect = Rect::new(11.0, 14.0, 36.0, 36.0);
const R_INPUT: Rect = Rect::new(54.0, 8.0, 330.0, 48.0);
const R_MIC: Rect = Rect::new(392.0, 14.0, 36.0, 36.0);
const R_VISION: Rect = Rect::new(434.0, 14.0, 36.0, 36.0);
const R_STOP: Rect = Rect::new(476.0, 14.0, 36.0, 36.0);
const R_CONSOLE: Rect = Rect::new(518.0, 14.0, 36.0, 36.0);
const R_CLOSE: Rect = Rect::new(558.0, 6.0, 16.0, 16.0);

// Confirm bar buttons (when expanded for confirm_request, pill height = 64 + gap 8 = y 72)
const R_CONFIRM_ALLOW: Rect = Rect::new(368.0, 114.0, 96.0, 30.0);
const R_CONFIRM_STOP: Rect = Rect::new(472.0, 114.0, 94.0, 30.0);

struct HudUiState {
    mode: HudVisualMode,
    input: String,
    cursor: usize, // character index in `input`
    selected_all: bool,
    history: Vec<String>,
    history_idx: Option<usize>,
    status: String,
    focused: bool,
    vision_on: bool,
    drawer_open: bool,
    confirm_summary: Option<String>,
    steps: VecDeque<StepLine>,
    hover: HitZone,
    pointer_inside: bool,
    last_active_at: Instant,
    pointer_x: f32,
    pointer_y: f32,
    last_click_at: Option<Instant>,
    last_esc_at: Option<Instant>,
    // Modifiers (compositor + physical fallback)
    shift: bool,
    caps: bool,
    ctrl: bool,
    phys_shift: bool,
    phys_ctrl: bool,
    // Client-side Wayland key repeat
    repeat_rate: i32,
    repeat_delay_ms: i32,
    held_key: Option<(u32, Instant, Instant)>,
    // Live microphone RMS level (0.0..1.0 normalized) + mute state
    mic_level: f32,
    mic_speech_active: bool,
    mic_muted: bool,
    started_at: Instant,
    dirty: bool,
    should_quit: bool,
}

impl HudUiState {
    fn new(qwen_model: &str) -> Self {
        Self {
            mode: HudVisualMode::Idle,
            input: String::new(),
            cursor: 0,
            selected_all: false,
            history: Vec::new(),
            history_idx: None,
            status: format!("IDLE · d1-omni + {qwen_model}"),
            focused: false,
            vision_on: false,
            drawer_open: false,
            confirm_summary: None,
            steps: VecDeque::with_capacity(8),
            hover: HitZone::None,
            pointer_inside: false,
            last_active_at: Instant::now(),
            pointer_x: -1.0,
            pointer_y: -1.0,
            last_click_at: None,
            last_esc_at: None,
            shift: false,
            caps: false,
            ctrl: false,
            phys_shift: false,
            phys_ctrl: false,
            repeat_rate: 28,
            repeat_delay_ms: 340,
            held_key: None,
            mic_level: 0.0,
            mic_speech_active: false,
            mic_muted: false,
            started_at: Instant::now(),
            dirty: true,
            should_quit: false,
        }
    }

    fn shift_active(&self) -> bool {
        self.shift || self.phys_shift
    }

    fn ctrl_active(&self) -> bool {
        self.ctrl || self.phys_ctrl
    }

    fn char_len(&self) -> usize {
        self.input.chars().count()
    }

    fn byte_idx_of_char(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.input.len())
    }

    fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.selected_all = false;
        self.history_idx = None;
    }

    fn insert_str(&mut self, s: &str) {
        if self.selected_all {
            self.input.clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        let max_add = 220usize.saturating_sub(self.char_len());
        if max_add == 0 {
            return;
        }
        let clean: String = s
            .chars()
            .filter(|c| !c.is_control() || *c == ' ')
            .take(max_add)
            .collect();
        let added = clean.chars().count();
        let b = self.byte_idx_of_char(self.cursor);
        self.input.insert_str(b, &clean);
        self.cursor += added;
        self.history_idx = None;
    }

    fn backspace(&mut self) {
        if self.selected_all {
            self.clear_input();
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let end_b = self.byte_idx_of_char(self.cursor);
        let start_b = self.byte_idx_of_char(self.cursor - 1);
        self.input.drain(start_b..end_b);
        self.cursor -= 1;
        self.history_idx = None;
    }

    fn delete_forward(&mut self) {
        if self.selected_all {
            self.clear_input();
            return;
        }
        if self.cursor >= self.char_len() {
            return;
        }
        let start_b = self.byte_idx_of_char(self.cursor);
        let end_b = self.byte_idx_of_char(self.cursor + 1);
        self.input.drain(start_b..end_b);
        self.history_idx = None;
    }

    fn delete_word_backward(&mut self) {
        if self.selected_all {
            self.clear_input();
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.input.chars().collect();
        let mut new_c = self.cursor;
        while new_c > 0 && chars[new_c - 1].is_whitespace() {
            new_c -= 1;
        }
        while new_c > 0 && !chars[new_c - 1].is_whitespace() {
            new_c -= 1;
        }
        let start_b = self.byte_idx_of_char(new_c);
        let end_b = self.byte_idx_of_char(self.cursor);
        self.input.drain(start_b..end_b);
        self.cursor = new_c;
        self.history_idx = None;
    }

    fn move_word_left(&mut self) {
        self.selected_all = false;
        let chars: Vec<char> = self.input.chars().collect();
        let mut c = self.cursor;
        while c > 0 && chars[c - 1].is_whitespace() {
            c -= 1;
        }
        while c > 0 && !chars[c - 1].is_whitespace() {
            c -= 1;
        }
        self.cursor = c;
    }

    fn move_word_right(&mut self) {
        self.selected_all = false;
        let chars: Vec<char> = self.input.chars().collect();
        let len = chars.len();
        let mut c = self.cursor;
        while c < len && !chars[c].is_whitespace() {
            c += 1;
        }
        while c < len && chars[c].is_whitespace() {
            c += 1;
        }
        self.cursor = c;
    }

    fn push_step(&mut self, line: StepLine) {
        if self.steps.len() >= 6 {
            self.steps.pop_front();
        }
        self.steps.push_back(line);
    }

    fn is_collapsed(&self) -> bool {
        let is_running = matches!(
            self.mode,
            HudVisualMode::RunningD1 | HudVisualMode::RunningFast | HudVisualMode::RunningSmart
        );
        if is_running {
            return !self.pointer_inside
                && !self.focused
                && !self.drawer_open
                && self.confirm_summary.is_none();
        }
        !self.pointer_inside
            && !self.focused
            && !self.drawer_open
            && self.confirm_summary.is_none()
            && self.input.is_empty()
            && matches!(self.mode, HudVisualMode::Idle | HudVisualMode::Done)
            && self.last_active_at.elapsed() >= Duration::from_millis(650)
    }

    fn desired_size(&self) -> (u32, u32) {
        if self.confirm_summary.is_some() {
            (LAYER_HUD_WIDTH, LAYER_HUD_CONFIRM_H)
        } else if self.drawer_open {
            (LAYER_HUD_WIDTH, LAYER_HUD_DRAWER_H)
        } else if self.is_collapsed() {
            (LAYER_HUD_NOTCH_W, LAYER_HUD_NOTCH_H)
        } else {
            (LAYER_HUD_WIDTH, LAYER_HUD_COMPACT_H)
        }
    }

    fn is_animating(&self) -> bool {
        matches!(
            self.mode,
            HudVisualMode::Listening
                | HudVisualMode::Speaking
                | HudVisualMode::RunningD1
                | HudVisualMode::RunningFast
                | HudVisualMode::RunningSmart
        ) || self.focused
            || self.held_key.is_some()
    }

    fn hit_test(&self, x: f32, y: f32) -> HitZone {
        if R_CLOSE.contains(x, y) {
            return HitZone::Close;
        }
        if R_METER.contains(x, y) {
            return HitZone::Meter;
        }
        if R_MIC.contains(x, y) {
            return HitZone::Mic;
        }
        if R_VISION.contains(x, y) {
            return HitZone::Vision;
        }
        if R_STOP.contains(x, y) {
            return HitZone::Stop;
        }
        if R_CONSOLE.contains(x, y) {
            return HitZone::Console;
        }
        if R_INPUT.contains(x, y) {
            return HitZone::Input;
        }
        if self.confirm_summary.is_some() {
            if R_CONFIRM_ALLOW.contains(x, y) {
                return HitZone::ConfirmAllow;
            }
            if R_CONFIRM_STOP.contains(x, y) {
                return HitZone::ConfirmStop;
            }
        }
        HitZone::None
    }

    fn apply_backend_event(&mut self, raw: &str, wl: &mut LayerShellClient) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let ty = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
        match ty {
            "mute_state" => {
                let m = v.get("muted").and_then(|b| b.as_bool()).unwrap_or(false);
                self.mic_muted = m;
                if m {
                    if self.mode == HudVisualMode::Listening {
                        self.mode = HudVisualMode::Idle;
                    }
                    self.mic_level = 0.0;
                    self.status = "MIC MUTED · right-click Mic or Ctrl+M to unmute".to_string();
                } else {
                    self.status = "MIC UNMUTED · ready".to_string();
                }
                self.dirty = true;
            }
            "listening" => {
                self.mode = HudVisualMode::Listening;
                self.mic_level = 0.0;
                self.mic_speech_active = false;
                self.status = "LISTENING · speak now (click Mic to finish)".to_string();
                self.dirty = true;
            }
            "mic_level" => {
                let rms = v.get("rms").and_then(|n| n.as_f64()).unwrap_or(0.0);
                let speaking = v.get("speaking").and_then(|b| b.as_bool()).unwrap_or(false);
                // Normalize typical 16-bit PCM speech RMS (80..2500) to 0.0..1.0
                self.mic_level = ((rms / 1800.0) as f32).clamp(0.0, 1.0);
                self.mic_speech_active = speaking;
                if self.mode == HudVisualMode::Listening {
                    self.status = if speaking {
                        "HEARING YOU · listening (click Mic to finish)".to_string()
                    } else {
                        format!("LISTENING · mic lvl {:.0} (speak now)", rms)
                    };
                }
                self.dirty = true;
            }
            "transcript" => {
                let text = v.get("text").and_then(|s| s.as_str()).unwrap_or("").trim();
                self.mic_level = 0.0;
                self.mic_speech_active = false;
                if !text.is_empty() {
                    self.input = text.to_string();
                    self.cursor = self.input.chars().count();
                    self.drawer_open = true;
                    self.status = format!("YOU · {}", truncate_chars(text, 48));
                    self.push_step(StepLine {
                        badge: "YOU".to_string(),
                        text: truncate_chars(text, 58),
                        latency_ms: None,
                        is_warn: false,
                        is_ok: true,
                        is_purple: true,
                    });
                } else {
                    self.mode = HudVisualMode::Idle;
                    self.status = "IDLE · no speech detected (try speaking closer)".to_string();
                }
                self.dirty = true;
            }
            "speaking" => {
                let text = v.get("text").and_then(|s| s.as_str()).unwrap_or("").trim();
                if !text.is_empty() {
                    self.mode = HudVisualMode::Speaking;
                    self.drawer_open = true;
                    self.status = format!("SKY · {}", truncate_chars(text, 48));
                    self.push_step(StepLine {
                        badge: "SKY".to_string(),
                        text: truncate_chars(text, 58),
                        latency_ms: None,
                        is_warn: false,
                        is_ok: true,
                        is_purple: true,
                    });
                    self.dirty = true;
                }
            }
            "speaking_done" => {
                if self.mode == HudVisualMode::Speaking {
                    self.mode = HudVisualMode::Done;
                    self.dirty = true;
                }
            }
            "run_started" => {
                let goal = v.get("goal").and_then(|s| s.as_str()).unwrap_or("");
                self.mode = HudVisualMode::RunningD1;
                self.confirm_summary = None;
                // Collapse HUD immediately during runs so it never blocks tabs/URL bar or gets clicked!
                self.drawer_open = false;
                self.pointer_inside = false;
                self.status = format!("RUN · {}", truncate_chars(goal, 48));
                // Yield keyboard focus while automation runs so ydotool types into target app!
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_NONE);
                let _ = wl.commit_surface();
                self.focused = false;
                self.held_key = None;
                self.dirty = true;
            }
            "step" => {
                let tier = v.get("tier").and_then(|s| s.as_str()).unwrap_or("s1");
                let action = v
                    .get("action_summary")
                    .or_else(|| v.get("action"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                let lat = v
                    .get("infer_ms")
                    .or_else(|| v.get("latency_ms"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0);
                let result_str = v.get("result").and_then(|s| s.as_str()).unwrap_or("ok");
                let ok = v
                    .get("ok")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(!result_str.starts_with("err"));
                let (badge, is_warn) = match tier {
                    "d1" | "d1_omni" | "tier0" => {
                        self.mode = HudVisualMode::RunningD1;
                        ("D1", false)
                    }
                    "s2" | "qwen4_smart" | "tier2" => {
                        self.mode = HudVisualMode::RunningSmart;
                        ("S2", true)
                    }
                    _ => {
                        self.mode = HudVisualMode::RunningFast;
                        ("S1", false)
                    }
                };
                self.status = format!("{badge} · {} ({lat}ms)", truncate_chars(action, 44));
                self.push_step(StepLine {
                    badge: badge.to_string(),
                    text: truncate_chars(action, 56),
                    latency_ms: Some(lat),
                    is_warn,
                    is_ok: ok,
                    is_purple: false,
                });
                self.dirty = true;
            }
            "confirm_request" => {
                let summary = v
                    .get("action_summary")
                    .and_then(|s| s.as_str())
                    .unwrap_or("High-risk desktop action")
                    .to_string();
                self.mode = HudVisualMode::Confirming;
                self.confirm_summary = Some(summary.clone());
                self.status = format!("CONFIRM · {}", truncate_chars(&summary, 42));
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
                let _ = wl.commit_surface();
                self.dirty = true;
            }
            "run_finished" => {
                let status = v
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("done")
                    .to_lowercase();
                let steps = v.get("steps").and_then(|n| n.as_u64()).unwrap_or(0);
                let msg = v
                    .get("summary")
                    .or_else(|| v.get("message"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                self.confirm_summary = None;
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
                let _ = wl.commit_surface();
                if status == "done" || status == "completed" {
                    self.mode = HudVisualMode::Done;
                    self.status = if msg.is_empty() {
                        format!("DONE · {steps} steps")
                    } else {
                        format!("DONE · {}", truncate_chars(msg, 46))
                    };
                } else {
                    self.mode = HudVisualMode::Error;
                    self.drawer_open = true;
                    self.status = format!(
                        "{} · {}",
                        status.to_uppercase(),
                        truncate_chars(msg, 42)
                    );
                    if !msg.is_empty() {
                        self.push_step(StepLine {
                            badge: "ERR".to_string(),
                            text: truncate_chars(msg, 58),
                            latency_ms: None,
                            is_warn: false,
                            is_ok: false,
                            is_purple: false,
                        });
                    }
                }
                self.dirty = true;
            }
            "error" => {
                let msg = v.get("message").and_then(|s| s.as_str()).unwrap_or("error");
                self.mode = HudVisualMode::Error;
                self.drawer_open = true;
                self.status = format!("ERR · {}", truncate_chars(msg, 46));
                self.push_step(StepLine {
                    badge: "ERR".to_string(),
                    text: truncate_chars(msg, 58),
                    latency_ms: None,
                    is_warn: false,
                    is_ok: false,
                    is_purple: false,
                });
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
                let _ = wl.commit_surface();
                self.dirty = true;
            }
            _ => {}
        }
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max || max < 2 {
        s.to_string()
    } else {
        let mut out: String = chars[..max - 1].iter().collect();
        out.push('…');
        out
    }
}

fn is_repeatable_key(kc: u32) -> bool {
    matches!(kc, 14 | 105 | 106 | 111) || evdev_to_char(kc, false, false).is_some()
}

/// Try connecting to Wayland `zwlr_layer_shell_v1` and running the native hovering carbon-fiber HUD.
/// Returns `Err` immediately before entering the loop if the compositor lacks layer-shell support.
pub fn run_native_layer_hud(
    qwen_model: String,
    cmd_tx: mpsc::UnboundedSender<HudCommand>,
    mut events_rx: broadcast::Receiver<String>,
) -> Result<()> {
    let mut wl = LayerShellClient::connect_overlay(
        LAYER_HUD_WIDTH,
        LAYER_HUD_COMPACT_H,
        LAYER_HUD_TOP_MARGIN,
    )?;

    eprintln!(
        "[sky-crash] native Wayland zwlr_layer_shell_v1 OVERLAY active ({}x{} @ {}x scale)",
        LAYER_HUD_WIDTH, LAYER_HUD_COMPACT_H, wl.buffer_scale
    );

    let font = load_system_font();
    let mut state = HudUiState::new(&qwen_model);

    while !state.should_quit {
        // Drain any pending backend events
        loop {
            match events_rx.try_recv() {
                Ok(raw) => state.apply_backend_event(&raw, &mut wl),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }

        // Process client-side Wayland key repeat
        if let Some((kc, pressed_at, last_rep)) = state.held_key {
            let delay = Duration::from_millis(state.repeat_delay_ms.max(150) as u64);
            let interval = Duration::from_millis((1000 / state.repeat_rate.clamp(5, 60)) as u64);
            let now = Instant::now();
            if now.duration_since(pressed_at) >= delay && now.duration_since(last_rep) >= interval {
                state.held_key = Some((kc, pressed_at, now));
                handle_key(kc, &mut state, &mut wl, &cmd_tx);
            }
        }

        // Resize layer-shell surface smoothly between top-center notch, compact pill, drawer & confirm
        let (target_w, target_h) = state.desired_size();
        if wl.configured && (wl.width != target_w || wl.height != target_h) {
            let _ = wl.request_resize(target_w, target_h);
            state.dirty = true;
        }

        // Render & commit if dirty or animating
        if wl.configured && (state.dirty || state.is_animating()) {
            let t = state.started_at.elapsed().as_secs_f32();
            wl.render_and_commit(|pixels, pw, ph, scale| {
                render_hud(pixels, pw, ph, scale as f32, &state, font.as_ref(), t);
            })?;
            state.dirty = false;
        }

        let poll_ms = if state.held_key.is_some() {
            16
        } else if state.is_animating() {
            33
        } else {
            100
        };
        let wl_events = wl.poll_events(poll_ms)?;
        for ev in wl_events {
            match ev {
                WaylandEvent::Configure {
                    serial,
                    width,
                    height,
                } => {
                    if width > 0 {
                        wl.width = width;
                    }
                    if height > 0 {
                        wl.height = height;
                    }
                    wl.configured = true;
                    wl.ack_configure(serial)?;
                    state.dirty = true;
                }
                WaylandEvent::Closed => {
                    state.should_quit = true;
                }
                WaylandEvent::PointerEnter { x, y } | WaylandEvent::PointerMotion { x, y } => {
                    let was_inside = state.pointer_inside;
                    state.pointer_inside = true;
                    state.last_active_at = Instant::now();
                    state.pointer_x = x as f32;
                    state.pointer_y = y as f32;
                    if !was_inside {
                        state.dirty = true;
                    }
                    let hz = state.hit_test(state.pointer_x, state.pointer_y);
                    if hz != state.hover {
                        state.hover = hz;
                        state.dirty = true;
                    }
                }
                WaylandEvent::PointerLeave => {
                    state.pointer_inside = false;
                    state.last_active_at = Instant::now();
                    state.pointer_x = -1.0;
                    state.pointer_y = -1.0;
                    if state.hover != HitZone::None {
                        state.hover = HitZone::None;
                    }
                    state.dirty = true;
                }
                WaylandEvent::PointerButton {
                    button: BTN_LEFT,
                    pressed: true,
                } => {
                    let zone = state.hit_test(state.pointer_x, state.pointer_y);
                    handle_click(zone, &mut state, &mut wl, &cmd_tx, font.as_ref());
                }
                WaylandEvent::PointerButton {
                    button: BTN_RIGHT,
                    pressed: true,
                } => {
                    let zone = state.hit_test(state.pointer_x, state.pointer_y);
                    if zone == HitZone::Mic {
                        state.mic_muted = !state.mic_muted;
                        if state.mic_muted && state.mode == HudVisualMode::Listening {
                            state.mode = HudVisualMode::Idle;
                            state.mic_level = 0.0;
                        }
                        state.status = if state.mic_muted {
                            "MIC MUTED · right-click Mic or Ctrl+M to unmute".to_string()
                        } else {
                            "MIC UNMUTED · ready".to_string()
                        };
                        let _ = cmd_tx.send(HudCommand::SetMuted(state.mic_muted));
                        state.dirty = true;
                    }
                }
                WaylandEvent::KeyboardEnter => {
                    state.focused = true;
                    state.dirty = true;
                }
                WaylandEvent::KeyboardLeave => {
                    state.focused = false;
                    state.held_key = None;
                    state.phys_shift = false;
                    state.phys_ctrl = false;
                    state.dirty = true;
                }
                WaylandEvent::Modifiers {
                    shift,
                    caps,
                    ctrl,
                    alt: _,
                } => {
                    state.shift = shift;
                    state.caps = caps;
                    state.ctrl = ctrl;
                }
                WaylandEvent::RepeatInfo { rate, delay } => {
                    if rate > 0 {
                        state.repeat_rate = rate;
                    }
                    if delay > 0 {
                        state.repeat_delay_ms = delay;
                    }
                }
                WaylandEvent::Key { keycode, pressed } => {
                    // Track physical shift/ctrl keys as backup alongside wl_keyboard.modifiers
                    match keycode {
                        42 | 54 => {
                            state.phys_shift = pressed;
                            continue;
                        }
                        29 | 97 => {
                            state.phys_ctrl = pressed;
                            continue;
                        }
                        _ => {}
                    }
                    if pressed {
                        handle_key(keycode, &mut state, &mut wl, &cmd_tx);
                        if is_repeatable_key(keycode) && !state.ctrl_active() {
                            let now = Instant::now();
                            state.held_key = Some((keycode, now, now));
                        }
                    } else if let Some((hk, _, _)) = state.held_key {
                        if hk == keycode {
                            state.held_key = None;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn compute_visible_window(input: &str, cursor: usize) -> (String, usize) {
    let chars: Vec<char> = input.chars().collect();
    let max_vis = 38usize;
    if chars.len() <= max_vis {
        return (input.to_string(), cursor.min(chars.len()));
    }
    let start = if cursor > max_vis - 4 {
        (cursor + 4).saturating_sub(max_vis).min(chars.len() - max_vis)
    } else {
        0
    };
    let end = (start + max_vis).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    (slice, cursor.saturating_sub(start))
}

fn measure_text_width(text: &str, px_size: f32, font: Option<&Font>) -> f32 {
    if let Some(f) = font {
        text.chars()
            .map(|ch| f.metrics(ch, px_size).advance_width)
            .sum()
    } else {
        text.chars().count() as f32 * 7.2
    }
}

fn handle_click(
    zone: HitZone,
    state: &mut HudUiState,
    wl: &mut LayerShellClient,
    cmd_tx: &mpsc::UnboundedSender<HudCommand>,
    font: Option<&Font>,
) {
    match zone {
        HitZone::Meter => {
            state.drawer_open = !state.drawer_open;
            state.dirty = true;
        }
        HitZone::Input => {
            let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
            let _ = wl.commit_surface();
            state.focused = true;
            let now = Instant::now();
            let is_double = state
                .last_click_at
                .map(|prev| now.duration_since(prev) < Duration::from_millis(320))
                .unwrap_or(false);
            state.last_click_at = Some(now);

            if is_double && !state.input.is_empty() {
                state.selected_all = true;
                state.cursor = state.char_len();
            } else {
                state.selected_all = false;
                // Place cursor at clicked horizontal offset inside visible input text
                let click_dx = (state.pointer_x - (R_INPUT.x + 2.0)).max(0.0);
                let (vis, _) = compute_visible_window(&state.input, state.cursor);
                let vis_start = state.cursor.saturating_sub(
                    compute_visible_window(&state.input, state.cursor).1,
                );
                let mut acc = 0.0f32;
                let mut best_i = 0usize;
                for (i, ch) in vis.chars().enumerate() {
                    let w = measure_text_width(&ch.to_string(), 14.5, font);
                    if click_dx < acc + w * 0.5 {
                        best_i = i;
                        break;
                    }
                    acc += w;
                    best_i = i + 1;
                }
                state.cursor = (vis_start + best_i).min(state.char_len());
            }
            state.dirty = true;
        }
        HitZone::Mic => {
            if state.mic_muted {
                state.status = "MIC MUTED · right-click Mic or Ctrl+M to unmute".to_string();
            } else if state.mode == HudVisualMode::Listening {
                // Second click stops recording immediately and transcribes!
                state.status = "TRANSCRIBING · Cohere ASR...".to_string();
                let _ = cmd_tx.send(HudCommand::StopListening);
            } else {
                state.mode = HudVisualMode::Listening;
                state.mic_level = 0.0;
                state.status = "LISTENING · speak now (click Mic to finish)".to_string();
                let _ = cmd_tx.send(HudCommand::ListenVoice {
                    vision: state.vision_on,
                });
            }
            state.dirty = true;
        }
        HitZone::Vision => {
            state.vision_on = !state.vision_on;
            state.status = if state.vision_on {
                "VISION ON · grim fallback forced".to_string()
            } else {
                "VISION AUTO · AT-SPI2 fast path".to_string()
            };
            state.dirty = true;
        }
        HitZone::Stop => {
            state.confirm_summary = None;
            state.mode = HudVisualMode::Idle;
            state.mic_level = 0.0;
            state.status = "STOPPED · kill-switch sent".to_string();
            let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
            let _ = wl.commit_surface();
            let _ = cmd_tx.send(HudCommand::StopListening);
            let _ = cmd_tx.send(HudCommand::Stop);
            state.dirty = true;
        }
        HitZone::Console => {
            let _ = cmd_tx.send(HudCommand::OpenConsole);
        }
        HitZone::Close => {
            state.should_quit = true;
        }
        HitZone::ConfirmAllow => {
            state.confirm_summary = None;
            state.mode = HudVisualMode::RunningD1;
            state.status = "APPROVED · resuming...".to_string();
            let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_NONE);
            let _ = wl.commit_surface();
            let _ = cmd_tx.send(HudCommand::Confirm {
                approved: true,
                abort_run: false,
            });
            state.dirty = true;
        }
        HitZone::ConfirmStop => {
            state.confirm_summary = None;
            state.mode = HudVisualMode::Idle;
            state.status = "ABORTED · action denied".to_string();
            let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
            let _ = wl.commit_surface();
            let _ = cmd_tx.send(HudCommand::Confirm {
                approved: false,
                abort_run: true,
            });
            state.dirty = true;
        }
        HitZone::None => {}
    }
}

fn handle_key(
    keycode: u32,
    state: &mut HudUiState,
    wl: &mut LayerShellClient,
    cmd_tx: &mpsc::UnboundedSender<HudCommand>,
) {
    // Ctrl shortcuts
    if state.ctrl_active() {
        match keycode {
            30 => {
                // Ctrl+A: select all
                if !state.input.is_empty() {
                    state.selected_all = true;
                    state.cursor = state.char_len();
                    state.dirty = true;
                }
                return;
            }
            22 => {
                // Ctrl+U: clear line
                state.clear_input();
                state.dirty = true;
                return;
            }
            14 | 17 => {
                // Ctrl+Backspace / Ctrl+W: delete previous word
                state.delete_word_backward();
                state.dirty = true;
                return;
            }
            105 => {
                // Ctrl+Left: jump word left
                state.move_word_left();
                state.dirty = true;
                return;
            }
            106 => {
                // Ctrl+Right: jump word right
                state.move_word_right();
                state.dirty = true;
                return;
            }
            47 => {
                // Ctrl+V: paste from Wayland clipboard via wl-paste at cursor
                if let Ok(out) = std::process::Command::new("wl-paste")
                    .arg("--no-newline")
                    .output()
                {
                    if out.status.success() {
                        let txt = String::from_utf8_lossy(&out.stdout);
                        state.insert_str(&txt);
                        state.dirty = true;
                    }
                }
                return;
            }
            46 => {
                // Ctrl+C: copy selected input via wl-copy, or stop running task
                if state.selected_all && !state.input.is_empty() {
                    if let Ok(mut child) = std::process::Command::new("wl-copy")
                        .stdin(std::process::Stdio::piped())
                        .spawn()
                    {
                        if let Some(mut stdin) = child.stdin.take() {
                            use std::io::Write;
                            let _ = stdin.write_all(state.input.as_bytes());
                        }
                    }
                    state.selected_all = false;
                } else {
                    let _ = cmd_tx.send(HudCommand::Stop);
                    state.clear_input();
                }
                state.dirty = true;
                return;
            }
            50 => {
                // Ctrl+M: toggle mic mute
                state.mic_muted = !state.mic_muted;
                if state.mic_muted && state.mode == HudVisualMode::Listening {
                    state.mode = HudVisualMode::Idle;
                    state.mic_level = 0.0;
                }
                state.status = if state.mic_muted {
                    "MIC MUTED · right-click Mic or Ctrl+M to unmute".to_string()
                } else {
                    "MIC UNMUTED · ready".to_string()
                };
                let _ = cmd_tx.send(HudCommand::SetMuted(state.mic_muted));
                state.dirty = true;
                return;
            }
            16 => {
                // Ctrl+Q: quit HUD
                state.should_quit = true;
                return;
            }
            _ => {}
        }
    }

    match keycode {
        1 => {
            // Freefall-style double-ESC instant kill switch (within 500 ms)
            let now = Instant::now();
            if let Some(prev) = state.last_esc_at {
                if now.duration_since(prev) <= Duration::from_millis(500) {
                    state.last_esc_at = None;
                    state.mode = HudVisualMode::Idle;
                    state.status = "KILLED · double-Esc".to_string();
                    state.focused = false;
                    state.drawer_open = false;
                    let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_NONE);
                    let _ = wl.commit_surface();
                    let _ = cmd_tx.send(HudCommand::StopListening);
                    let _ = cmd_tx.send(HudCommand::Stop);
                    state.dirty = true;
                    return;
                }
            }
            state.last_esc_at = Some(now);
            // Single ESC: deselect -> clear input -> collapse drawer -> yield focus & auto-hide
            if state.selected_all {
                state.selected_all = false;
            } else if !state.input.is_empty() {
                state.clear_input();
            } else if state.drawer_open {
                state.drawer_open = false;
            } else {
                state.focused = false;
                state.pointer_inside = false;
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_NONE);
                let _ = wl.commit_surface();
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
                let _ = wl.commit_surface();
            }
            state.dirty = true;
        }
        14 => {
            // BACKSPACE
            state.backspace();
            state.dirty = true;
        }
        111 => {
            // DELETE
            state.delete_forward();
            state.dirty = true;
        }
        105 => {
            // LEFT arrow
            state.selected_all = false;
            state.cursor = state.cursor.saturating_sub(1);
            state.dirty = true;
        }
        106 => {
            // RIGHT arrow
            state.selected_all = false;
            state.cursor = (state.cursor + 1).min(state.char_len());
            state.dirty = true;
        }
        102 => {
            // HOME
            state.selected_all = false;
            state.cursor = 0;
            state.dirty = true;
        }
        107 => {
            // END
            state.selected_all = false;
            state.cursor = state.char_len();
            state.dirty = true;
        }
        103 => {
            // UP arrow: previous command in history
            if !state.history.is_empty() {
                let next_idx = match state.history_idx {
                    None => state.history.len() - 1,
                    Some(i) => i.saturating_sub(1),
                };
                state.history_idx = Some(next_idx);
                state.input = state.history[next_idx].clone();
                state.cursor = state.char_len();
                state.selected_all = false;
                state.dirty = true;
            }
        }
        108 => {
            // DOWN arrow: next command in history
            if let Some(i) = state.history_idx {
                if i + 1 < state.history.len() {
                    state.history_idx = Some(i + 1);
                    state.input = state.history[i + 1].clone();
                    state.cursor = state.char_len();
                } else {
                    state.clear_input();
                }
                state.selected_all = false;
                state.dirty = true;
            }
        }
        28 | 96 => {
            // ENTER / KPENTER
            let goal = state.input.trim().to_string();
            if !goal.is_empty() {
                if state.history.last().map(|s| s.as_str()) != Some(goal.as_str()) {
                    state.history.push(goal.clone());
                    if state.history.len() > 30 {
                        state.history.remove(0);
                    }
                }
                state.clear_input();
                state.mode = HudVisualMode::RunningD1;
                state.drawer_open = true;
                state.status = format!("RUN · {}", truncate_chars(&goal, 48));
                state.push_step(StepLine {
                    badge: "YOU".to_string(),
                    text: truncate_chars(&goal, 58),
                    latency_ms: None,
                    is_warn: false,
                    is_ok: true,
                    is_purple: true,
                });
                let _ = cmd_tx.send(HudCommand::RunGoal {
                    goal,
                    vision: state.vision_on,
                });
                state.dirty = true;
            }
        }
        kc => {
            if let Some(ch) = evdev_to_char(kc, state.shift_active(), state.caps) {
                let mut tmp = [0u8; 4];
                state.insert_str(ch.encode_utf8(&mut tmp));
                state.dirty = true;
            }
        }
    }
}

// ============================================================================
// Hardware Carbon-Fiber Anti-Aliased Software Renderer (ARGB8888 Premultiplied)
// ============================================================================

#[derive(Clone, Copy)]
struct Rgba(u8, u8, u8, u8);

impl Rgba {
    const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(r, g, b, 255)
    }
    const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self(r, g, b, a)
    }
}

struct Canvas<'a> {
    pixels: &'a mut [u32],
    w: u32,
    h: u32,
    s: f32,
}

impl<'a> Canvas<'a> {
    fn new(pixels: &'a mut [u32], w: u32, h: u32, scale: f32) -> Self {
        pixels.fill(0);
        Self {
            pixels,
            w,
            h,
            s: scale,
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, c: Rgba, coverage: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let alpha = ((c.3 as f32 / 255.0) * coverage).clamp(0.0, 1.0);
        if alpha <= 0.001 {
            return;
        }
        let idx = (y as u32 * self.w + x as u32) as usize;
        let dst = self.pixels[idx];
        let da = ((dst >> 24) & 0xFF) as f32 / 255.0;
        let dr = ((dst >> 16) & 0xFF) as f32;
        let dg = ((dst >> 8) & 0xFF) as f32;
        let db = (dst & 0xFF) as f32;

        let sr = c.0 as f32 * alpha;
        let sg = c.1 as f32 * alpha;
        let sb = c.2 as f32 * alpha;
        let inv = 1.0 - alpha;

        let out_a = (alpha + da * inv).clamp(0.0, 1.0);
        let out_r = (sr + dr * inv).clamp(0.0, 255.0) as u32;
        let out_g = (sg + dg * inv).clamp(0.0, 255.0) as u32;
        let out_b = (sb + db * inv).clamp(0.0, 255.0) as u32;
        let out_au = (out_a * 255.0).round() as u32;
        self.pixels[idx] = (out_au << 24) | (out_r << 16) | (out_g << 8) | out_b;
    }

    #[inline]
    fn carbon_texel(&self, px: i32, py: i32, y_frac: f32) -> Rgba {
        let cell = (3.0 * self.s).round().max(2.0) as i32;
        let cx = px.div_euclid(cell);
        let cy = py.div_euclid(cell);
        let phase = (cx + cy).rem_euclid(4);
        let sub_x = px.rem_euclid(cell) as f32 / cell as f32;
        let sub_y = py.rem_euclid(cell) as f32 / cell as f32;

        let weave = match phase {
            0 => 14.0 + 4.0 * (1.0 - sub_x),
            1 => 19.0 + 5.0 * (1.0 - sub_y),
            2 => 9.0 + 3.0 * sub_x,
            _ => 12.0 + 3.0 * sub_y,
        };
        let shade = (1.0 - y_frac * 0.25) * weave;
        let v = shade.clamp(6.0, 28.0) as u8;
        Rgba::rgba(v, v, v.saturating_add(2), 248)
    }

    fn fill_carbon_panel(&mut self, r: Rect, radius: f32, border_col: Rgba, border_w: f32) {
        let s = self.s;
        let rx = r.x * s;
        let ry = r.y * s;
        let rw = r.w * s;
        let rh = r.h * s;
        let rad = radius * s;
        let bw = border_w * s;

        let x0 = (rx.floor() as i32 - 2).max(0);
        let y0 = (ry.floor() as i32 - 2).max(0);
        let x1 = ((rx + rw).ceil() as i32 + 2).min(self.w as i32);
        let y1 = ((ry + rh).ceil() as i32 + 2).min(self.h as i32);

        let cx = rx + rw * 0.5;
        let cy = ry + rh * 0.5;
        let hx = rw * 0.5 - rad;
        let hy = rh * 0.5 - rad;

        for y in y0..y1 {
            let yf = ((y as f32 - ry) / rh).clamp(0.0, 1.0);
            for x in x0..x1 {
                let dx = (x as f32 + 0.5 - cx).abs() - hx;
                let dy = (y as f32 + 0.5 - cy).abs() - hy;
                let outside = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - rad;
                let cov = (0.5 - outside).clamp(0.0, 1.0);
                if cov <= 0.001 {
                    continue;
                }
                let base = self.carbon_texel(x, y, yf);
                self.blend_pixel(x, y, base, cov);

                if outside < -bw * 0.5
                    && (y as f32 - ry) < (bw + 1.2 * s)
                    && (y as f32 - ry) >= bw * 0.6
                {
                    self.blend_pixel(x, y, Rgba::rgba(255, 255, 255, 20), cov);
                }

                let inner_cov = (0.5 - (outside + bw)).clamp(0.0, 1.0);
                let ring_cov = (cov - inner_cov).clamp(0.0, 1.0);
                if ring_cov > 0.001 {
                    self.blend_pixel(x, y, border_col, ring_cov);
                }
            }
        }
    }

    fn fill_round_rect(&mut self, r: Rect, radius: f32, fill: Rgba, border: Option<(Rgba, f32)>) {
        let s = self.s;
        let rx = r.x * s;
        let ry = r.y * s;
        let rw = r.w * s;
        let rh = r.h * s;
        let rad = radius * s;

        let x0 = (rx.floor() as i32 - 2).max(0);
        let y0 = (ry.floor() as i32 - 2).max(0);
        let x1 = ((rx + rw).ceil() as i32 + 2).min(self.w as i32);
        let y1 = ((ry + rh).ceil() as i32 + 2).min(self.h as i32);

        let cx = rx + rw * 0.5;
        let cy = ry + rh * 0.5;
        let hx = (rw * 0.5 - rad).max(0.0);
        let hy = (rh * 0.5 - rad).max(0.0);

        for y in y0..y1 {
            for x in x0..x1 {
                let dx = (x as f32 + 0.5 - cx).abs() - hx;
                let dy = (y as f32 + 0.5 - cy).abs() - hy;
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.001 {
                    continue;
                }
                self.blend_pixel(x, y, fill, cov);
                if let Some((bc, bw_l)) = border {
                    let bw = bw_l * s;
                    let inner_cov = (0.5 - (dist + bw)).clamp(0.0, 1.0);
                    let ring = (cov - inner_cov).clamp(0.0, 1.0);
                    if ring > 0.001 {
                        self.blend_pixel(x, y, bc, ring);
                    }
                }
            }
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, col: Rgba) {
        let s = self.s;
        let scx = cx * s;
        let scy = cy * s;
        let sr = r * s;
        let x0 = ((scx - sr).floor() as i32 - 1).max(0);
        let y0 = ((scy - sr).floor() as i32 - 1).max(0);
        let x1 = ((scx + sr).ceil() as i32 + 2).min(self.w as i32);
        let y1 = ((scy + sr).ceil() as i32 + 2).min(self.h as i32);
        for y in y0..y1 {
            for x in x0..x1 {
                let d = (x as f32 + 0.5 - scx).hypot(y as f32 + 0.5 - scy) - sr;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.001 {
                    self.blend_pixel(x, y, col, cov);
                }
            }
        }
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, thickness: f32, col: Rgba) {
        let s = self.s;
        let scx = cx * s;
        let scy = cy * s;
        let sr = r * s;
        let half = thickness * s * 0.5;
        let pad = sr + half + 2.0;
        let x0 = ((scx - pad).floor() as i32).max(0);
        let y0 = ((scy - pad).floor() as i32).max(0);
        let x1 = ((scx + pad).ceil() as i32 + 1).min(self.w as i32);
        let y1 = ((scy + pad).ceil() as i32 + 1).min(self.h as i32);
        for y in y0..y1 {
            for x in x0..x1 {
                let d = ((x as f32 + 0.5 - scx).hypot(y as f32 + 0.5 - scy) - sr).abs() - half;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.001 {
                    self.blend_pixel(x, y, col, cov);
                }
            }
        }
    }

    fn stroke_line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, thickness: f32, col: Rgba) {
        let s = self.s;
        let ax = x1 * s;
        let ay = y1 * s;
        let bx = x2 * s;
        let by = y2 * s;
        let half = thickness * s * 0.5;
        let min_x = (ax.min(bx) - half - 2.0).floor().max(0.0) as i32;
        let min_y = (ay.min(by) - half - 2.0).floor().max(0.0) as i32;
        let max_x = ((ax.max(bx) + half + 2.0).ceil() as i32).min(self.w as i32);
        let max_y = ((ay.max(by) + half + 2.0).ceil() as i32).min(self.h as i32);

        let vx = bx - ax;
        let vy = by - ay;
        let len2 = (vx * vx + vy * vy).max(0.0001);

        for y in min_y..max_y {
            for x in min_x..max_x {
                let px = x as f32 + 0.5 - ax;
                let py = y as f32 + 0.5 - ay;
                let t = ((px * vx + py * vy) / len2).clamp(0.0, 1.0);
                let dist = (px - vx * t).hypot(py - vy * t) - half;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.001 {
                    self.blend_pixel(x, y, col, cov);
                }
            }
        }
    }

    fn draw_text(
        &mut self,
        text: &str,
        x_logical: f32,
        baseline_y_logical: f32,
        px_size_logical: f32,
        col: Rgba,
        max_width_logical: f32,
        font: Option<&Font>,
    ) -> f32 {
        if let Some(f) = font {
            let s = self.s;
            let px_size = px_size_logical * s;
            let mut pen_x = x_logical * s;
            let max_x = (x_logical + max_width_logical) * s;
            let base_y = baseline_y_logical * s;

            for ch in text.chars() {
                let (metrics, bitmap) = f.rasterize(ch, px_size);
                if pen_x + metrics.advance_width > max_x {
                    break;
                }
                let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
                let gy0 = (base_y - metrics.height as f32 - metrics.ymin as f32).round() as i32;
                for row in 0..metrics.height {
                    for col_i in 0..metrics.width {
                        let a = bitmap[row * metrics.width + col_i];
                        if a > 2 {
                            self.blend_pixel(
                                gx0 + col_i as i32,
                                gy0 + row as i32,
                                col,
                                a as f32 / 255.0,
                            );
                        }
                    }
                }
                pen_x += metrics.advance_width;
            }
            (pen_x / s) - x_logical
        } else {
            self.draw_fallback_text(
                text,
                x_logical,
                baseline_y_logical - px_size_logical * 0.72,
                col,
                max_width_logical,
            )
        }
    }

    fn draw_fallback_text(&mut self, text: &str, x: f32, y: f32, col: Rgba, max_w: f32) -> f32 {
        let mut cx = x;
        for ch in text.chars() {
            if cx + 7.0 > x + max_w {
                break;
            }
            let glyph = fallback_glyph_5x7(ch);
            for (row, bits) in glyph.iter().enumerate() {
                for bit in 0..5 {
                    if (bits & (1 << (4 - bit))) != 0 {
                        self.fill_round_rect(
                            Rect::new(cx + bit as f32 * 1.2, y + row as f32 * 1.3, 1.2, 1.3),
                            0.0,
                            col,
                            None,
                        );
                    }
                }
            }
            cx += 7.2;
        }
        cx - x
    }
}

fn render_hud(
    pixels: &mut [u32],
    pw: u32,
    ph: u32,
    scale: f32,
    st: &HudUiState,
    font: Option<&Font>,
    t: f32,
) {
    let mut c = Canvas::new(pixels, pw, ph, scale);

    // Subtle neon-purple micro-accent palette (strictly small details only; base stays matte black carbon)
    const NEON_PURPLE: Rgba = Rgba::rgb(168, 85, 247);
    const NEON_PURPLE_HI: Rgba = Rgba::rgb(192, 132, 252);

    // 0. Auto-hidden minimal top-center notch line when idle (blocks zero screen content!)
    let logical_w = pw as f32 / scale;
    if st.is_collapsed() || logical_w <= (LAYER_HUD_NOTCH_W + 24) as f32 {
        let notch_w = (logical_w - 4.0).max(20.0);
        let notch_h = (ph as f32 / scale - 2.0).clamp(4.0, 8.0);
        let nx = (logical_w - notch_w) * 0.5;
        let ny = 1.0;
        c.fill_round_rect(
            Rect::new(nx, ny, notch_w, notch_h),
            notch_h * 0.5,
            Rgba::rgba(14, 14, 18, 225),
            Some((Rgba::rgba(72, 72, 82, 200), 0.9)),
        );
        // Crisp thin neon-purple center indicator line
        let line_w = (notch_w * 0.36).max(28.0);
        c.fill_round_rect(
            Rect::new((logical_w - line_w) * 0.5, ny + (notch_h - 2.0) * 0.5, line_w, 2.0),
            1.0,
            Rgba::rgba(168, 85, 247, 220),
            None,
        );
        return;
    }

    // 1. Main Floating Matte Carbon-Fiber Pill (580 x 64)
    let pill_border = match st.mode {
        HudVisualMode::Listening => Rgba::rgb(34, 197, 94),
        HudVisualMode::Speaking => NEON_PURPLE,
        HudVisualMode::RunningD1 => Rgba::rgb(212, 212, 216),
        HudVisualMode::RunningFast => Rgba::rgb(161, 161, 170),
        HudVisualMode::RunningSmart => Rgba::rgb(217, 119, 6),
        HudVisualMode::Confirming | HudVisualMode::Error => Rgba::rgb(220, 38, 38),
        HudVisualMode::Done => Rgba::rgb(34, 197, 94),
        HudVisualMode::Idle => {
            if st.focused {
                NEON_PURPLE
            } else {
                Rgba::rgb(63, 63, 70)
            }
        }
    };
    c.fill_carbon_panel(
        Rect::new(
            0.5,
            0.5,
            LAYER_HUD_WIDTH as f32 - 1.0,
            LAYER_HUD_COMPACT_H as f32 - 1.0,
        ),
        14.0,
        pill_border,
        1.25,
    );

    // 2. Left 3-bar hardware level meter bezel
    let meter_bg = if st.hover == HitZone::Meter {
        Rgba::rgb(24, 24, 28)
    } else {
        Rgba::rgb(8, 8, 10)
    };
    let meter_rim = if st.hover == HitZone::Meter || st.mode == HudVisualMode::Speaking {
        NEON_PURPLE
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_METER, 8.0, meter_bg, Some((meter_rim, 1.0)));

    let bar_col = match st.mode {
        HudVisualMode::Listening => {
            if st.mic_speech_active {
                Rgba::rgb(74, 222, 128)
            } else {
                Rgba::rgb(34, 197, 94)
            }
        }
        HudVisualMode::Speaking => NEON_PURPLE_HI,
        HudVisualMode::Confirming | HudVisualMode::Error => Rgba::rgb(239, 68, 68),
        HudVisualMode::RunningSmart => Rgba::rgb(245, 158, 11),
        HudVisualMode::RunningD1 | HudVisualMode::RunningFast => NEON_PURPLE_HI,
        _ => Rgba::rgb(161, 161, 170),
    };
    let active_meter = matches!(
        st.mode,
        HudVisualMode::Listening
            | HudVisualMode::Speaking
            | HudVisualMode::RunningD1
            | HudVisualMode::RunningFast
            | HudVisualMode::RunningSmart
    );
    for (i, phase) in [0.0f32, 1.4, 2.8].iter().enumerate() {
        let h = if st.mode == HudVisualMode::Listening {
            // Drive bars directly from live PipeWire microphone RMS level!
            let wave = 0.65 + 0.35 * (t * 9.0 + phase).sin();
            (5.0 + st.mic_level * 18.0 * wave).clamp(5.0, 22.0)
        } else if active_meter {
            6.0 + 13.0 * (0.5 + 0.5 * (t * 8.0 + phase).sin())
        } else {
            [8.0, 14.0, 10.0][i]
        };
        let bx = R_METER.x + 9.0 + i as f32 * 7.0;
        let by = R_METER.y + (R_METER.h - h) * 0.5;
        c.fill_round_rect(Rect::new(bx, by, 3.2, h), 1.5, bar_col, None);
    }

    // 3. Center Input Field + Selection + Caret + Telemetry Status
    if st.input.is_empty() {
        let prompt = if st.focused {
            "Type command & press Enter..."
        } else {
            "Ask Sky Crash or press Mic..."
        };
        c.draw_text(
            prompt,
            R_INPUT.x + 2.0,
            29.0,
            14.5,
            Rgba::rgb(113, 113, 122),
            R_INPUT.w - 6.0,
            font,
        );
        if st.focused && ((t * 2.2) as i32 % 2 == 0) {
            c.fill_round_rect(
                Rect::new(R_INPUT.x + 2.0, 15.0, 1.8, 17.0),
                0.5,
                NEON_PURPLE_HI,
                None,
            );
        }
    } else {
        let (vis, rel_cursor) = compute_visible_window(&st.input, st.cursor);
        let vis_w = measure_text_width(&vis, 14.5, font).min(R_INPUT.w - 8.0);
        if st.selected_all {
            c.fill_round_rect(
                Rect::new(R_INPUT.x, 13.0, vis_w + 6.0, 21.0),
                4.0,
                Rgba::rgba(168, 85, 247, 75),
                None,
            );
        }
        c.draw_text(
            &vis,
            R_INPUT.x + 2.0,
            29.0,
            14.5,
            Rgba::rgb(244, 244, 245),
            R_INPUT.w - 8.0,
            font,
        );
        if st.focused && !st.selected_all && ((t * 2.2) as i32 % 2 == 0) {
            let prefix: String = vis.chars().take(rel_cursor).collect();
            let caret_dx = measure_text_width(&prefix, 14.5, font).min(R_INPUT.w - 8.0);
            c.fill_round_rect(
                Rect::new(R_INPUT.x + 2.0 + caret_dx, 15.0, 1.8, 17.0),
                0.5,
                NEON_PURPLE_HI,
                None,
            );
        }
    }

    let status_col = match st.mode {
        HudVisualMode::Listening | HudVisualMode::Done => Rgba::rgb(74, 222, 128),
        HudVisualMode::Speaking => NEON_PURPLE_HI,
        HudVisualMode::RunningSmart => Rgba::rgb(251, 191, 36),
        HudVisualMode::Confirming | HudVisualMode::Error => Rgba::rgb(248, 113, 113),
        _ => Rgba::rgb(139, 139, 148),
    };
    c.draw_text(
        &st.status,
        R_INPUT.x + 2.0,
        49.0,
        10.5,
        status_col,
        R_INPUT.w - 4.0,
        font,
    );

    // 4. Right Hardware Action Buttons (Mic, Vision, Stop, Console)
    // 4a. Mic Button (supports Mute slash indicator)
    let mic_listening = st.mode == HudVisualMode::Listening && !st.mic_muted;
    let mic_fill = if st.mic_muted {
        Rgba::rgb(46, 18, 18)
    } else if mic_listening {
        Rgba::rgb(20, 83, 45)
    } else if st.hover == HitZone::Mic {
        Rgba::rgb(34, 30, 42)
    } else {
        Rgba::rgb(22, 22, 26)
    };
    let mic_rim = if st.mic_muted {
        Rgba::rgb(220, 38, 38)
    } else if mic_listening {
        Rgba::rgb(34, 197, 94)
    } else if st.hover == HitZone::Mic {
        NEON_PURPLE
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_MIC, 8.0, mic_fill, Some((mic_rim, 1.0)));
    let mic_icon_col = if st.mic_muted {
        Rgba::rgb(148, 148, 158)
    } else {
        Rgba::rgb(236, 236, 240)
    };
    draw_icon_mic(&mut c, R_MIC.x + 18.0, R_MIC.y + 18.0, mic_icon_col);
    if st.mic_muted {
        c.stroke_line(
            R_MIC.x + 8.0,
            R_MIC.y + 8.0,
            R_MIC.x + 28.0,
            R_MIC.y + 28.0,
            2.0,
            Rgba::rgb(239, 68, 68),
        );
    }

    // 4b. Vision Toggle Button
    let vis_fill = if st.vision_on {
        Rgba::rgb(36, 30, 46)
    } else if st.hover == HitZone::Vision {
        Rgba::rgb(34, 30, 42)
    } else {
        Rgba::rgb(22, 22, 26)
    };
    let vis_rim = if st.vision_on || st.hover == HitZone::Vision {
        NEON_PURPLE
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_VISION, 8.0, vis_fill, Some((vis_rim, 1.0)));
    draw_icon_eye(&mut c, R_VISION.x + 18.0, R_VISION.y + 18.0, Rgba::rgb(228, 228, 231));
    if st.vision_on {
        c.fill_circle(R_VISION.x + 29.0, R_VISION.y + 7.0, 2.6, NEON_PURPLE_HI);
    }

    // 4c. Stop Button (matte dark crimson anodized)
    let stop_fill = if st.hover == HitZone::Stop {
        Rgba::rgb(185, 28, 28)
    } else {
        Rgba::rgb(42, 13, 15)
    };
    let stop_rim = if st.hover == HitZone::Stop {
        Rgba::rgb(239, 68, 68)
    } else {
        Rgba::rgb(127, 29, 29)
    };
    c.fill_round_rect(R_STOP, 8.0, stop_fill, Some((stop_rim, 1.0)));
    c.fill_round_rect(
        Rect::new(R_STOP.x + 12.5, R_STOP.y + 12.5, 11.0, 11.0),
        2.0,
        if st.hover == HitZone::Stop {
            Rgba::rgb(255, 255, 255)
        } else {
            Rgba::rgb(248, 113, 113)
        },
        None,
    );

    // 4d. Console / Settings Button (sliders icon -> opens full 5-tab Carbon Console)
    let gear_fill = if st.hover == HitZone::Console {
        Rgba::rgb(34, 30, 42)
    } else {
        Rgba::rgb(22, 22, 26)
    };
    let gear_rim = if st.hover == HitZone::Console {
        NEON_PURPLE
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_CONSOLE, 8.0, gear_fill, Some((gear_rim, 1.0)));
    draw_icon_sliders(&mut c, R_CONSOLE.x + 18.0, R_CONSOLE.y + 18.0, Rgba::rgb(212, 212, 216));

    // 4e. Subtle top-right close `×` micro-button
    let close_col = if st.hover == HitZone::Close {
        NEON_PURPLE_HI
    } else {
        Rgba::rgb(82, 82, 91)
    };
    c.stroke_line(563.0, 10.0, 570.0, 17.0, 1.4, close_col);
    c.stroke_line(570.0, 10.0, 563.0, 17.0, 1.4, close_col);

    // 5. Optional Expandable Confirm Card OR Live Telemetry / Speech Drawer (below 8px transparent gap!)
    if let Some(ref summary) = st.confirm_summary {
        let card = Rect::new(0.5, 72.0, LAYER_HUD_WIDTH as f32 - 1.0, 85.0);
        c.fill_carbon_panel(card, 12.0, Rgba::rgb(220, 38, 38), 1.25);
        c.draw_text(
            "HIGH-RISK ACTION CONFIRMATION",
            14.0,
            92.0,
            10.5,
            Rgba::rgb(248, 113, 113),
            350.0,
            font,
        );
        c.draw_text(
            summary,
            14.0,
            116.0,
            13.0,
            Rgba::rgb(244, 244, 245),
            345.0,
            font,
        );

        let allow_bg = if st.hover == HitZone::ConfirmAllow {
            Rgba::rgb(22, 163, 74)
        } else {
            Rgba::rgb(20, 83, 45)
        };
        c.fill_round_rect(
            R_CONFIRM_ALLOW,
            7.0,
            allow_bg,
            Some((Rgba::rgb(34, 197, 94), 1.0)),
        );
        c.draw_text(
            "ALLOW",
            R_CONFIRM_ALLOW.x + 24.0,
            R_CONFIRM_ALLOW.y + 19.5,
            12.0,
            Rgba::rgb(255, 255, 255),
            80.0,
            font,
        );

        let deny_bg = if st.hover == HitZone::ConfirmStop {
            Rgba::rgb(220, 38, 38)
        } else {
            Rgba::rgb(69, 10, 10)
        };
        c.fill_round_rect(
            R_CONFIRM_STOP,
            7.0,
            deny_bg,
            Some((Rgba::rgb(239, 68, 68), 1.0)),
        );
        c.draw_text(
            "STOP",
            R_CONFIRM_STOP.x + 28.0,
            R_CONFIRM_STOP.y + 19.5,
            12.0,
            Rgba::rgb(255, 255, 255),
            80.0,
            font,
        );
    } else if st.drawer_open && ph as f32 / scale >= 180.0 {
        let card = Rect::new(0.5, 72.0, LAYER_HUD_WIDTH as f32 - 1.0, 155.0);
        c.fill_carbon_panel(card, 12.0, Rgba::rgb(52, 52, 60), 1.1);
        c.draw_text(
            "LIVE SPEECH & TELEMETRY  (click left meter to collapse · sliders for Console)",
            14.0,
            90.0,
            10.0,
            Rgba::rgb(113, 113, 122),
            550.0,
            font,
        );

        if st.steps.is_empty() {
            c.draw_text(
                "Ready. Type a command above or click Mic to speak.",
                14.0,
                124.0,
                12.5,
                Rgba::rgb(139, 139, 148),
                540.0,
                font,
            );
        } else {
            for (idx, step) in st.steps.iter().rev().take(4).enumerate() {
                let row_y = 100.0 + idx as f32 * 28.0;
                let (badge_bg, badge_fg) = if !step.is_ok {
                    (Rgba::rgb(127, 29, 29), Rgba::rgb(254, 202, 202))
                } else if step.is_purple {
                    (Rgba::rgb(59, 20, 92), NEON_PURPLE_HI)
                } else if step.is_warn {
                    (Rgba::rgb(120, 53, 15), Rgba::rgb(253, 230, 138))
                } else {
                    (Rgba::rgb(39, 39, 42), Rgba::rgb(244, 244, 245))
                };
                c.fill_round_rect(Rect::new(14.0, row_y, 34.0, 19.0), 4.0, badge_bg, None);
                c.draw_text(&step.badge, 19.0, row_y + 13.5, 9.5, badge_fg, 30.0, font);
                c.draw_text(
                    &step.text,
                    56.0,
                    row_y + 14.0,
                    11.5,
                    if step.is_purple {
                        Rgba::rgb(244, 244, 245)
                    } else {
                        Rgba::rgb(212, 212, 216)
                    },
                    440.0,
                    font,
                );
                if let Some(ms) = step.latency_ms {
                    let ms_txt = format!("{ms}ms");
                    c.draw_text(
                        &ms_txt,
                        512.0,
                        row_y + 13.5,
                        10.5,
                        Rgba::rgb(113, 113, 122),
                        56.0,
                        font,
                    );
                }
            }
        }
    }
}

fn draw_icon_mic(c: &mut Canvas, cx: f32, cy: f32, col: Rgba) {
    c.fill_round_rect(Rect::new(cx - 3.0, cy - 8.5, 6.0, 10.5), 3.0, col, None);
    c.stroke_line(cx - 5.5, cy - 1.5, cx - 5.5, cy + 2.5, 1.5, col);
    c.stroke_line(cx + 5.5, cy - 1.5, cx + 5.5, cy + 2.5, 1.5, col);
    c.stroke_line(cx - 5.5, cy + 2.5, cx - 2.5, cy + 5.2, 1.5, col);
    c.stroke_line(cx + 5.5, cy + 2.5, cx + 2.5, cy + 5.2, 1.5, col);
    c.stroke_line(cx - 2.5, cy + 5.2, cx + 2.5, cy + 5.2, 1.5, col);
    c.stroke_line(cx, cy + 5.2, cx, cy + 8.5, 1.5, col);
    c.stroke_line(cx - 3.5, cy + 8.5, cx + 3.5, cy + 8.5, 1.5, col);
}

fn draw_icon_eye(c: &mut Canvas, cx: f32, cy: f32, col: Rgba) {
    c.stroke_line(cx - 8.0, cy, cx - 3.5, cy - 4.8, 1.5, col);
    c.stroke_line(cx - 3.5, cy - 4.8, cx + 3.5, cy - 4.8, 1.5, col);
    c.stroke_line(cx + 3.5, cy - 4.8, cx + 8.0, cy, 1.5, col);
    c.stroke_line(cx - 8.0, cy, cx - 3.5, cy + 4.8, 1.5, col);
    c.stroke_line(cx - 3.5, cy + 4.8, cx + 3.5, cy + 4.8, 1.5, col);
    c.stroke_line(cx + 3.5, cy + 4.8, cx + 8.0, cy, 1.5, col);
    c.stroke_circle(cx, cy, 2.8, 1.5, col);
}

fn draw_icon_sliders(c: &mut Canvas, cx: f32, cy: f32, col: Rgba) {
    for (dy, kx) in [(-5.0f32, -2.5f32), (0.0, 3.0), (5.0, -1.0)] {
        c.stroke_line(cx - 7.5, cy + dy, cx + 7.5, cy + dy, 1.4, col);
        c.fill_circle(cx + kx, cy + dy, 2.3, col);
    }
}

fn load_system_font() -> Option<Font> {
    let preferred = [
        "/usr/share/fonts/TTF/Inter-Medium.ttf",
        "/usr/share/fonts/inter/Inter-Medium.ttf",
        "/usr/share/fonts/TTF/Inter-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Medium.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Medium.ttf",
        "/usr/share/fonts/TTF/JetBrainsMono-Medium.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ];
    for p in preferred {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(font);
            }
        }
    }
    if let Some(found) = find_any_ttf(PathBuf::from("/usr/share/fonts"), 3) {
        if let Ok(bytes) = std::fs::read(found) {
            if let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(font);
            }
        }
    }
    None
}

fn find_any_ttf(dir: PathBuf, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            if name.ends_with(".ttf")
                && !name.contains("emoji")
                && !name.contains("symbol")
                && !name.contains("math")
            {
                return Some(p);
            }
        } else if p.is_dir() {
            subdirs.push(p);
        }
    }
    for d in subdirs {
        if let Some(found) = find_any_ttf(d, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn fallback_glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        ' ' => [0x00; 7],
        _ => [0x00, 0x00, 0x0E, 0x0E, 0x0E, 0x00, 0x00],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_transparent_corners_and_opaque_carbon_pill() {
        let mut pixels = vec![0u32; (LAYER_HUD_WIDTH * LAYER_HUD_COMPACT_H) as usize];
        let mut st = HudUiState::new("qwen4-35b-a3b-strata");
        st.insert_str("open firefox");
        st.move_word_left();
        st.insert_str("fast ");
        assert_eq!(st.input, "open fast firefox");
        st.delete_word_backward();
        assert_eq!(st.input, "open firefox");

        render_hud(
            &mut pixels,
            LAYER_HUD_WIDTH,
            LAYER_HUD_COMPACT_H,
            1.0,
            &st,
            None,
            0.0,
        );
        assert_eq!(pixels[0], 0);
        let mid = pixels[(32 * LAYER_HUD_WIDTH + 200) as usize];
        let alpha = (mid >> 24) & 0xFF;
        assert!(alpha > 200, "expected opaque carbon center, got alpha={alpha}");
        assert_eq!(st.hit_test(410.0, 32.0), HitZone::Mic);
        assert_eq!(st.hit_test(452.0, 32.0), HitZone::Vision);
        assert_eq!(st.hit_test(494.0, 32.0), HitZone::Stop);
        assert_eq!(st.hit_test(536.0, 32.0), HitZone::Console);
    }
}
