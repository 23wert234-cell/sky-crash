//! Native Wayland `zwlr_layer_shell_v1` matte carbon-fiber floating HUD.
//!
//! Renders directly to a per-pixel transparent ARGB8888 `LAYER_OVERLAY` surface anchored
//! top-center on Hyprland / HyDE / KDE Plasma 6 — zero browser window, zero window border,
//! zero tiling, zero `hyprland.conf` window rules required.

use crate::ui::wayland_proto::{
    evdev_to_char, LayerShellClient, WaylandEvent, BTN_LEFT, KB_INTERACTIVITY_NONE,
    KB_INTERACTIVITY_ON_DEMAND,
};
use anyhow::Result;
use fontdue::{Font, FontSettings};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;
use tokio::sync::{broadcast, mpsc};

pub const LAYER_HUD_WIDTH: u32 = 580;
pub const LAYER_HUD_COMPACT_H: u32 = 64;
pub const LAYER_HUD_DRAWER_H: u32 = 216;
pub const LAYER_HUD_CONFIRM_H: u32 = 158;
pub const LAYER_HUD_TOP_MARGIN: i32 = 12;

/// Commands sent from the native Wayland HUD thread into the async Sky Crash runtime.
#[derive(Debug, Clone)]
pub enum HudCommand {
    RunGoal { goal: String, vision: bool },
    ListenVoice { vision: bool },
    Stop,
    OpenConsole,
    Confirm { approved: bool, abort_run: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudVisualMode {
    Idle,
    Listening,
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
    latency_ms: u64,
    is_warn: bool,
    is_ok: bool,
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
    status: String,
    focused: bool,
    vision_on: bool,
    drawer_open: bool,
    confirm_summary: Option<String>,
    steps: VecDeque<StepLine>,
    hover: HitZone,
    pointer_x: f32,
    pointer_y: f32,
    shift: bool,
    caps: bool,
    ctrl: bool,
    started_at: Instant,
    dirty: bool,
    should_quit: bool,
}

impl HudUiState {
    fn new(qwen_model: &str) -> Self {
        Self {
            mode: HudVisualMode::Idle,
            input: String::new(),
            status: format!("IDLE · d1-omni + {qwen_model}"),
            focused: false,
            vision_on: false,
            drawer_open: false,
            confirm_summary: None,
            steps: VecDeque::with_capacity(8),
            hover: HitZone::None,
            pointer_x: -1.0,
            pointer_y: -1.0,
            shift: false,
            caps: false,
            ctrl: false,
            started_at: Instant::now(),
            dirty: true,
            should_quit: false,
        }
    }

    fn desired_height(&self) -> u32 {
        if self.confirm_summary.is_some() {
            LAYER_HUD_CONFIRM_H
        } else if self.drawer_open {
            LAYER_HUD_DRAWER_H
        } else {
            LAYER_HUD_COMPACT_H
        }
    }

    fn is_animating(&self) -> bool {
        matches!(
            self.mode,
            HudVisualMode::Listening
                | HudVisualMode::RunningD1
                | HudVisualMode::RunningFast
                | HudVisualMode::RunningSmart
        ) || self.focused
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
            "listening" => {
                self.mode = HudVisualMode::Listening;
                self.status = "LISTENING · Cohere ASR...".to_string();
                self.dirty = true;
            }
            "transcript" => {
                let text = v.get("text").and_then(|s| s.as_str()).unwrap_or("");
                if !text.is_empty() {
                    self.input = text.to_string();
                    self.status = format!("HEARD · {text}");
                } else {
                    self.mode = HudVisualMode::Idle;
                    self.status = "IDLE · no speech detected".to_string();
                }
                self.dirty = true;
            }
            "run_started" => {
                let goal = v.get("goal").and_then(|s| s.as_str()).unwrap_or("");
                self.mode = HudVisualMode::RunningD1;
                self.confirm_summary = None;
                self.drawer_open = true;
                self.steps.clear();
                self.status = format!("RUN · {}", truncate_chars(goal, 48));
                // Yield keyboard focus while automation runs so ydotool types into target app!
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_NONE);
                self.focused = false;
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
                if self.steps.len() >= 5 {
                    self.steps.pop_front();
                }
                self.steps.push_back(StepLine {
                    badge: badge.to_string(),
                    text: truncate_chars(action, 56),
                    latency_ms: lat,
                    is_warn,
                    is_ok: ok,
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
                if status == "done" || status == "completed" {
                    self.mode = HudVisualMode::Done;
                    self.status = if msg.is_empty() {
                        format!("DONE · {steps} steps")
                    } else {
                        format!("DONE · {}", truncate_chars(msg, 46))
                    };
                } else {
                    self.mode = HudVisualMode::Error;
                    self.status = format!(
                        "{} · {}",
                        status.to_uppercase(),
                        truncate_chars(msg, 42)
                    );
                }
                self.dirty = true;
            }
            "error" => {
                let msg = v.get("message").and_then(|s| s.as_str()).unwrap_or("error");
                self.mode = HudVisualMode::Error;
                self.status = format!("ERR · {}", truncate_chars(msg, 46));
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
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

        // Resize layer-shell surface if expanded/confirm state changed
        let target_h = state.desired_height();
        if wl.configured && wl.height != target_h {
            let _ = wl.request_resize(LAYER_HUD_WIDTH, target_h);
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

        let poll_ms = if state.is_animating() { 33 } else { 100 };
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
                    state.pointer_x = x as f32;
                    state.pointer_y = y as f32;
                    let hz = state.hit_test(state.pointer_x, state.pointer_y);
                    if hz != state.hover {
                        state.hover = hz;
                        state.dirty = true;
                    }
                }
                WaylandEvent::PointerLeave => {
                    state.pointer_x = -1.0;
                    state.pointer_y = -1.0;
                    if state.hover != HitZone::None {
                        state.hover = HitZone::None;
                        state.dirty = true;
                    }
                }
                WaylandEvent::PointerButton {
                    button: BTN_LEFT,
                    pressed: true,
                } => {
                    let zone = state.hit_test(state.pointer_x, state.pointer_y);
                    handle_click(zone, &mut state, &mut wl, &cmd_tx);
                }
                WaylandEvent::KeyboardEnter => {
                    state.focused = true;
                    state.dirty = true;
                }
                WaylandEvent::KeyboardLeave => {
                    state.focused = false;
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
                WaylandEvent::Key {
                    keycode,
                    pressed: true,
                } => {
                    handle_key(keycode, &mut state, &mut wl, &cmd_tx);
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn handle_click(
    zone: HitZone,
    state: &mut HudUiState,
    wl: &mut LayerShellClient,
    cmd_tx: &mpsc::UnboundedSender<HudCommand>,
) {
    match zone {
        HitZone::Meter => {
            state.drawer_open = !state.drawer_open;
            state.dirty = true;
        }
        HitZone::Input => {
            let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
            state.focused = true;
            state.dirty = true;
        }
        HitZone::Mic => {
            state.mode = HudVisualMode::Listening;
            state.status = "LISTENING · Cohere ASR...".to_string();
            let _ = cmd_tx.send(HudCommand::ListenVoice {
                vision: state.vision_on,
            });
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
            state.status = "STOPPED · kill-switch sent".to_string();
            let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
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
    if state.ctrl {
        match keycode {
            22 => {
                // Ctrl+U: clear line
                state.input.clear();
                state.dirty = true;
                return;
            }
            17 => {
                // Ctrl+W: delete last word
                let trimmed = state.input.trim_end();
                if let Some(pos) = trimmed.rfind(' ') {
                    state.input.truncate(pos + 1);
                } else {
                    state.input.clear();
                }
                state.dirty = true;
                return;
            }
            47 => {
                // Ctrl+V: paste from Wayland clipboard via wl-paste
                if let Ok(out) = std::process::Command::new("wl-paste")
                    .arg("--no-newline")
                    .output()
                {
                    if out.status.success() {
                        let txt = String::from_utf8_lossy(&out.stdout);
                        let clean: String = txt
                            .chars()
                            .filter(|c| !c.is_control() || *c == ' ')
                            .take(200)
                            .collect();
                        state.input.push_str(&clean);
                        state.dirty = true;
                    }
                }
                return;
            }
            46 => {
                // Ctrl+C: stop or clear
                let _ = cmd_tx.send(HudCommand::Stop);
                state.input.clear();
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
            // ESC: close drawer or clear input & yield focus cleanly across two commits
            if !state.input.is_empty() {
                state.input.clear();
            } else if state.drawer_open {
                state.drawer_open = false;
            } else {
                state.focused = false;
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_NONE);
                let _ = wl.commit_surface();
                let _ = wl.set_keyboard_interactivity(KB_INTERACTIVITY_ON_DEMAND);
                let _ = wl.commit_surface();
            }
            state.dirty = true;
        }
        14 => {
            // BACKSPACE
            state.input.pop();
            state.dirty = true;
        }
        28 | 96 => {
            // ENTER / KPENTER
            let goal = state.input.trim().to_string();
            if !goal.is_empty() {
                state.input.clear();
                state.mode = HudVisualMode::RunningD1;
                state.drawer_open = true;
                state.status = format!("RUN · {}", truncate_chars(&goal, 48));
                let _ = cmd_tx.send(HudCommand::RunGoal {
                    goal,
                    vision: state.vision_on,
                });
                state.dirty = true;
            }
        }
        kc => {
            if let Some(ch) = evdev_to_char(kc, state.shift, state.caps) {
                if state.input.chars().count() < 180 {
                    state.input.push(ch);
                    state.dirty = true;
                }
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
        // Clear to 100% transparent ARGB8888 (0x00000000)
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

        // Premultiplied Porter-Duff "over"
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

    /// Woven 2x2 matte carbon-fiber twill color at physical pixel `(px, py)`.
    #[inline]
    fn carbon_texel(&self, px: i32, py: i32, y_frac: f32) -> Rgba {
        // Scale weave period with buffer scale so twill grain stays crisp on HiDPI
        let cell = (3.0 * self.s).round().max(2.0) as i32;
        let cx = px.div_euclid(cell);
        let cy = py.div_euclid(cell);
        let phase = (cx + cy).rem_euclid(4);
        let sub_x = px.rem_euclid(cell) as f32 / cell as f32;
        let sub_y = py.rem_euclid(cell) as f32 / cell as f32;

        // Subtle directional fiber sheen inside each weave cell
        let weave = match phase {
            0 => 14.0 + 4.0 * (1.0 - sub_x),
            1 => 19.0 + 5.0 * (1.0 - sub_y),
            2 => 9.0 + 3.0 * sub_x,
            _ => 12.0 + 3.0 * sub_y,
        };
        // Machined top-to-bottom subtle shading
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

                // Crisp top inner specular rim (machined edge catchlight)
                if outside < -bw * 0.5 && (y as f32 - ry) < (bw + 1.2 * s) && (y as f32 - ry) >= bw * 0.6 {
                    self.blend_pixel(x, y, Rgba::rgba(255, 255, 255, 20), cov);
                }

                // Crisp anti-aliased border ring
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

    /// Draw anti-aliased text using `fontdue` (or fallback 5x7 crisp bitmap) and return logical advance width.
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
                            self.blend_pixel(gx0 + col_i as i32, gy0 + row as i32, col, a as f32 / 255.0);
                        }
                    }
                }
                pen_x += metrics.advance_width;
            }
            (pen_x / s) - x_logical
        } else {
            self.draw_fallback_text(text, x_logical, baseline_y_logical - px_size_logical * 0.72, col, max_width_logical)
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

    // 1. Main Floating Matte Carbon-Fiber Pill (580 x 64)
    let pill_border = match st.mode {
        HudVisualMode::Listening => Rgba::rgb(34, 197, 94),
        HudVisualMode::RunningD1 => Rgba::rgb(212, 212, 216),
        HudVisualMode::RunningFast => Rgba::rgb(161, 161, 170),
        HudVisualMode::RunningSmart => Rgba::rgb(217, 119, 6),
        HudVisualMode::Confirming | HudVisualMode::Error => Rgba::rgb(220, 38, 38),
        HudVisualMode::Done => Rgba::rgb(34, 197, 94),
        HudVisualMode::Idle => {
            if st.focused {
                Rgba::rgb(113, 113, 122)
            } else {
                Rgba::rgb(63, 63, 70)
            }
        }
    };
    c.fill_carbon_panel(
        Rect::new(0.5, 0.5, LAYER_HUD_WIDTH as f32 - 1.0, LAYER_HUD_COMPACT_H as f32 - 1.0),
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
    c.fill_round_rect(R_METER, 8.0, meter_bg, Some((Rgba::rgb(63, 63, 70), 1.0)));

    let bar_col = match st.mode {
        HudVisualMode::Listening => Rgba::rgb(34, 197, 94),
        HudVisualMode::Confirming | HudVisualMode::Error => Rgba::rgb(239, 68, 68),
        HudVisualMode::RunningSmart => Rgba::rgb(245, 158, 11),
        HudVisualMode::RunningD1 | HudVisualMode::RunningFast => Rgba::rgb(244, 244, 245),
        _ => Rgba::rgb(161, 161, 170),
    };
    let active_meter = matches!(
        st.mode,
        HudVisualMode::Listening
            | HudVisualMode::RunningD1
            | HudVisualMode::RunningFast
            | HudVisualMode::RunningSmart
    );
    for (i, phase) in [0.0f32, 1.4, 2.8].iter().enumerate() {
        let h = if active_meter {
            6.0 + 13.0 * (0.5 + 0.5 * (t * 8.0 + phase).sin())
        } else {
            [8.0, 14.0, 10.0][i]
        };
        let bx = R_METER.x + 9.0 + i as f32 * 7.0;
        let by = R_METER.y + (R_METER.h - h) * 0.5;
        c.fill_round_rect(Rect::new(bx, by, 3.2, h), 1.5, bar_col, None);
    }

    // 3. Center Input Field + Telemetry Status
    if st.input.is_empty() {
        let prompt = if st.focused {
            "Type command & press Enter..."
        } else {
            "Ask Sky Crash or press mic..."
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
        if st.focused && ((t * 2.0) as i32 % 2 == 0) {
            c.fill_round_rect(
                Rect::new(R_INPUT.x + 2.0, 15.0, 1.6, 17.0),
                0.5,
                Rgba::rgb(244, 244, 245),
                None,
            );
        }
    } else {
        // Show trailing characters if input exceeds visible box width
        let display = if st.input.chars().count() > 42 {
            let skip = st.input.chars().count() - 42;
            st.input.chars().skip(skip).collect::<String>()
        } else {
            st.input.clone()
        };
        let adv = c.draw_text(
            &display,
            R_INPUT.x + 2.0,
            29.0,
            14.5,
            Rgba::rgb(244, 244, 245),
            R_INPUT.w - 10.0,
            font,
        );
        if st.focused && ((t * 2.0) as i32 % 2 == 0) {
            c.fill_round_rect(
                Rect::new(R_INPUT.x + 4.0 + adv, 15.0, 1.6, 17.0),
                0.5,
                Rgba::rgb(244, 244, 245),
                None,
            );
        }
    }

    let status_col = match st.mode {
        HudVisualMode::Listening | HudVisualMode::Done => Rgba::rgb(74, 222, 128),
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
    // 4a. Mic Button
    let mic_listening = st.mode == HudVisualMode::Listening;
    let mic_fill = if mic_listening {
        Rgba::rgb(20, 83, 45)
    } else if st.hover == HitZone::Mic {
        Rgba::rgb(38, 38, 44)
    } else {
        Rgba::rgb(22, 22, 26)
    };
    let mic_rim = if mic_listening {
        Rgba::rgb(34, 197, 94)
    } else if st.hover == HitZone::Mic {
        Rgba::rgb(98, 98, 108)
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_MIC, 8.0, mic_fill, Some((mic_rim, 1.0)));
    draw_icon_mic(&mut c, R_MIC.x + 18.0, R_MIC.y + 18.0, Rgba::rgb(236, 236, 240));

    // 4b. Vision Toggle Button
    let vis_fill = if st.vision_on {
        Rgba::rgb(42, 42, 48)
    } else if st.hover == HitZone::Vision {
        Rgba::rgb(38, 38, 44)
    } else {
        Rgba::rgb(22, 22, 26)
    };
    let vis_rim = if st.vision_on {
        Rgba::rgb(228, 228, 231)
    } else if st.hover == HitZone::Vision {
        Rgba::rgb(98, 98, 108)
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_VISION, 8.0, vis_fill, Some((vis_rim, 1.0)));
    draw_icon_eye(&mut c, R_VISION.x + 18.0, R_VISION.y + 18.0, Rgba::rgb(228, 228, 231));
    if st.vision_on {
        c.fill_circle(R_VISION.x + 29.0, R_VISION.y + 7.0, 2.6, Rgba::rgb(34, 197, 94));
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
        Rgba::rgb(38, 38, 44)
    } else {
        Rgba::rgb(22, 22, 26)
    };
    let gear_rim = if st.hover == HitZone::Console {
        Rgba::rgb(98, 98, 108)
    } else {
        Rgba::rgb(63, 63, 70)
    };
    c.fill_round_rect(R_CONSOLE, 8.0, gear_fill, Some((gear_rim, 1.0)));
    draw_icon_sliders(&mut c, R_CONSOLE.x + 18.0, R_CONSOLE.y + 18.0, Rgba::rgb(212, 212, 216));

    // 4e. Subtle top-right close `×` micro-button
    let close_col = if st.hover == HitZone::Close {
        Rgba::rgb(244, 244, 245)
    } else {
        Rgba::rgb(82, 82, 91)
    };
    c.stroke_line(563.0, 10.0, 570.0, 17.0, 1.4, close_col);
    c.stroke_line(570.0, 10.0, 563.0, 17.0, 1.4, close_col);

    // 5. Optional Expandable Confirm Card OR Live Telemetry Step Drawer (below 8px transparent gap!)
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
        c.draw_text("ALLOW", R_CONFIRM_ALLOW.x + 24.0, R_CONFIRM_ALLOW.y + 19.5, 12.0, Rgba::rgb(255, 255, 255), 80.0, font);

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
        c.draw_text("STOP", R_CONFIRM_STOP.x + 28.0, R_CONFIRM_STOP.y + 19.5, 12.0, Rgba::rgb(255, 255, 255), 80.0, font);
    } else if st.drawer_open && ph as f32 / scale >= 180.0 {
        let card = Rect::new(0.5, 72.0, LAYER_HUD_WIDTH as f32 - 1.0, 143.0);
        c.fill_carbon_panel(card, 12.0, Rgba::rgb(52, 52, 60), 1.1);
        c.draw_text(
            "LIVE TELEMETRY  (click left meter to collapse · sliders for Console)",
            14.0,
            90.0,
            10.0,
            Rgba::rgb(113, 113, 122),
            550.0,
            font,
        );

        if st.steps.is_empty() {
            c.draw_text(
                "Ready. Type a command above or press Mic.",
                14.0,
                122.0,
                12.5,
                Rgba::rgb(139, 139, 148),
                540.0,
                font,
            );
        } else {
            for (idx, step) in st.steps.iter().rev().take(4).enumerate() {
                let row_y = 100.0 + idx as f32 * 26.0;
                let badge_bg = if !step.is_ok {
                    Rgba::rgb(127, 29, 29)
                } else if step.is_warn {
                    Rgba::rgb(120, 53, 15)
                } else {
                    Rgba::rgb(39, 39, 42)
                };
                c.fill_round_rect(Rect::new(14.0, row_y, 28.0, 18.0), 4.0, badge_bg, None);
                c.draw_text(
                    &step.badge,
                    20.0,
                    row_y + 13.0,
                    10.0,
                    Rgba::rgb(244, 244, 245),
                    24.0,
                    font,
                );
                c.draw_text(
                    &step.text,
                    50.0,
                    row_y + 13.5,
                    11.5,
                    Rgba::rgb(212, 212, 216),
                    445.0,
                    font,
                );
                let ms = format!("{}ms", step.latency_ms);
                c.draw_text(
                    &ms,
                    512.0,
                    row_y + 13.0,
                    10.5,
                    Rgba::rgb(113, 113, 122),
                    56.0,
                    font,
                );
            }
        }
    }
}

fn draw_icon_mic(c: &mut Canvas, cx: f32, cy: f32, col: Rgba) {
    // Capsule
    c.fill_round_rect(Rect::new(cx - 3.0, cy - 8.5, 6.0, 10.5), 3.0, col, None);
    // Cradle U-sides + bottom bar
    c.stroke_line(cx - 5.5, cy - 1.5, cx - 5.5, cy + 2.5, 1.5, col);
    c.stroke_line(cx + 5.5, cy - 1.5, cx + 5.5, cy + 2.5, 1.5, col);
    c.stroke_line(cx - 5.5, cy + 2.5, cx - 2.5, cy + 5.2, 1.5, col);
    c.stroke_line(cx + 5.5, cy + 2.5, cx + 2.5, cy + 5.2, 1.5, col);
    c.stroke_line(cx - 2.5, cy + 5.2, cx + 2.5, cy + 5.2, 1.5, col);
    // Stem + stand
    c.stroke_line(cx, cy + 5.2, cx, cy + 8.5, 1.5, col);
    c.stroke_line(cx - 3.5, cy + 8.5, cx + 3.5, cy + 8.5, 1.5, col);
}

fn draw_icon_eye(c: &mut Canvas, cx: f32, cy: f32, col: Rgba) {
    // Crisp geometric aperture / eye outline
    c.stroke_line(cx - 8.0, cy, cx - 3.5, cy - 4.8, 1.5, col);
    c.stroke_line(cx - 3.5, cy - 4.8, cx + 3.5, cy - 4.8, 1.5, col);
    c.stroke_line(cx + 3.5, cy - 4.8, cx + 8.0, cy, 1.5, col);
    c.stroke_line(cx - 8.0, cy, cx - 3.5, cy + 4.8, 1.5, col);
    c.stroke_line(cx - 3.5, cy + 4.8, cx + 3.5, cy + 4.8, 1.5, col);
    c.stroke_line(cx + 3.5, cy + 4.8, cx + 8.0, cy, 1.5, col);
    c.stroke_circle(cx, cy, 2.8, 1.5, col);
}

fn draw_icon_sliders(c: &mut Canvas, cx: f32, cy: f32, col: Rgba) {
    // 3 horizontal hardware fader bars with knobs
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
    // Shallow fallback scan of /usr/share/fonts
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
        let st = HudUiState::new("qwen4-35b-a3b-strata");
        render_hud(
            &mut pixels,
            LAYER_HUD_WIDTH,
            LAYER_HUD_COMPACT_H,
            1.0,
            &st,
            None,
            0.0,
        );
        // Extreme top-left corner (0,0) must be 100% transparent outside the 14px rounded pill
        assert_eq!(pixels[0], 0);
        // Center pixel inside carbon pill must be opaque dark carbon
        let mid = pixels[(32 * LAYER_HUD_WIDTH + 200) as usize];
        let alpha = (mid >> 24) & 0xFF;
        assert!(alpha > 200, "expected opaque carbon center, got alpha={alpha}");
        // Hit zones match button coordinates
        assert_eq!(st.hit_test(410.0, 32.0), HitZone::Mic);
        assert_eq!(st.hit_test(452.0, 32.0), HitZone::Vision);
        assert_eq!(st.hit_test(494.0, 32.0), HitZone::Stop);
        assert_eq!(st.hit_test(536.0, 32.0), HitZone::Console);
    }
}
