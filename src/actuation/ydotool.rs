//! Wayland input actuation via `ydotool` (`/dev/uinput`) and `wl-copy` Unicode/multiline paste.

use crate::actuation::keycodes::{is_terminal_class, mouse_button_hex, resolve_hotkey_sequence};
use crate::config::ActuationConfig;
use crate::safety::killswitch::KillSwitch;
use crate::types::{MouseButton, ScrollDirection, UISnapshot};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum ActuationError {
    #[error("Aborted by user kill-switch")]
    AbortedByUser,
    #[error("Target coordinate ({0}, {1}) is out of bounds")]
    OutOfBounds(i32, i32),
    #[error("Element id {0} not found in current snapshot")]
    ElementNotFound(u32),
    #[error("Command execution failed: {0}")]
    CommandFailed(String),
    #[error("Invalid action arguments: {0}")]
    InvalidArgs(String),
}

pub fn should_use_direct_ascii_type(text: &str, cfg: &ActuationConfig) -> bool {
    cfg.keyboard_layout.eq_ignore_ascii_case("us")
        && text.len() <= cfg.ascii_direct_type_max_len
        && text.bytes().all(|b| (32..=126).contains(&b))
}

pub fn apply_calibration(x: i32, y: i32, cfg: &ActuationConfig) -> (i32, i32) {
    let tx = ((x + cfg.offset_x) as f64 * cfg.scale_x).round() as i32;
    let ty = ((y + cfg.offset_y) as f64 * cfg.scale_y).round() as i32;
    (tx, ty)
}

#[derive(Clone)]
pub struct YdotoolDriver {
    cfg: ActuationConfig,
    killswitch: Arc<KillSwitch>,
}

/// RAII guard that marks `KillSwitch::mouse_busy` only while Sky Crash is actively
/// moving, clicking, dragging, or scrolling the mouse cursor.
struct MouseBusyGuard {
    ks: Arc<KillSwitch>,
}

impl MouseBusyGuard {
    fn acquire(ks: &Arc<KillSwitch>) -> Self {
        ks.set_mouse_busy(true);
        Self { ks: Arc::clone(ks) }
    }
}

impl Drop for MouseBusyGuard {
    fn drop(&mut self) {
        self.ks.set_mouse_busy(false);
    }
}

impl YdotoolDriver {
    pub fn new(cfg: ActuationConfig, killswitch: Arc<KillSwitch>) -> Self {
        Self { cfg, killswitch }
    }

    async fn run_ydotool(&self, args: &[&str]) -> Result<(), ActuationError> {
        self.killswitch.check()?;
        let sock = self.cfg.resolved_ydotool_socket();
        let out = tokio::time::timeout(
            Duration::from_millis(1200),
            Command::new("ydotool")
                .args(args)
                .env("YDOTOOL_SOCKET", sock)
                .output(),
        )
        .await
        .map_err(|_| ActuationError::CommandFailed("ydotool timed out".to_string()))?
        .map_err(|e| ActuationError::CommandFailed(format!("ydotool spawn failed: {e}")))?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(ActuationError::CommandFailed(format!(
                "ydotool {:?} failed: {err}",
                args
            )));
        }
        Ok(())
    }

    pub async fn release_all_modifiers(&self) {
        let sock = self.cfg.resolved_ydotool_socket();
        let _ = Command::new("ydotool")
            .args(["key", "29:0", "42:0", "56:0", "125:0"])
            .env("YDOTOOL_SOCKET", sock)
            .output()
            .await;
    }

    fn ydotool_socket_exists(&self) -> bool {
        std::path::Path::new(&self.cfg.resolved_ydotool_socket()).exists()
    }

    async fn run_wtype(&self, args: &[String]) -> Result<(), ActuationError> {
        self.killswitch.check()?;
        let out = tokio::time::timeout(
            Duration::from_millis(1200),
            Command::new("wtype").args(args).output(),
        )
        .await
        .map_err(|_| ActuationError::CommandFailed("wtype timed out".to_string()))?
        .map_err(|e| ActuationError::CommandFailed(format!("wtype spawn failed: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(ActuationError::CommandFailed(format!("wtype failed: {err}")));
        }
        Ok(())
    }

    async fn run_hypr_movecursor(&self, x: i32, y: i32) -> Result<(), ActuationError> {
        self.killswitch.check()?;
        let out = tokio::time::timeout(
            Duration::from_millis(800),
            Command::new("hyprctl")
                .args(["dispatch", "movecursor", &x.to_string(), &y.to_string()])
                .output(),
        )
        .await
        .map_err(|_| ActuationError::CommandFailed("hyprctl movecursor timed out".to_string()))?
        .map_err(|e| ActuationError::CommandFailed(format!("hyprctl spawn failed: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(ActuationError::CommandFailed(format!(
                "hyprctl movecursor failed: {err}"
            )));
        }
        Ok(())
    }

    pub async fn move_absolute(&self, x: i32, y: i32) -> Result<(), ActuationError> {
        let (cx, cy) = apply_calibration(x, y, &self.cfg);
        let cx = cx.max(0);
        let cy = cy.max(0);

        // On Hyprland, native `hyprctl dispatch movecursor` uses exact logical desktop pixels
        // with zero uinput/tablet scaling quirks — always prefer it!
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            if self.run_hypr_movecursor(cx, cy).await.is_ok() {
                return Ok(());
            }
        }

        if !self.ydotool_socket_exists() {
            return Err(ActuationError::CommandFailed(format!(
                "ydotoold socket not found at {} (on KDE/non-Hyprland, run: sudo systemctl enable --now ydotool.service)",
                self.cfg.resolved_ydotool_socket().display()
            )));
        }

        let xs = cx.to_string();
        let ys = cy.to_string();
        // On KDE Plasma 6 Wayland, `ydotool mousemove --absolute` is famously broken
        // (KWin maps virtual tablet coords into the top-left corner).
        // Resetting with relative EV_REL to origin and moving relatively works reliably on KWin.
        let is_kde = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("kde");
        if is_kde {
            self.run_ydotool(&["mousemove", "--", "-9999", "-9999"])
                .await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
            // Move in small bounded chunks (<= 64 px) so KWin's Adaptive pointer
            // acceleration does not overshoot into the toolbar or wrong monitor!
            let mut rem_x = cx;
            let mut rem_y = cy;
            const MAX_CHUNK: i32 = 64;
            while rem_x > 0 || rem_y > 0 {
                let sx = rem_x.min(MAX_CHUNK);
                let sy = rem_y.min(MAX_CHUNK);
                let sxs = sx.to_string();
                let sys = sy.to_string();
                self.run_ydotool(&["mousemove", "--", &sxs, &sys]).await?;
                rem_x -= sx;
                rem_y -= sy;
            }
            return Ok(());
        }

        self.run_ydotool(&["mousemove", "--absolute", "-x", &xs, "-y", &ys])
            .await
    }

    pub async fn click_xy(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        clicks: u8,
        bounds: Option<(i32, i32, i32, i32)>,
    ) -> Result<(), ActuationError> {
        let (cx, cy) = apply_calibration(x, y, &self.cfg);
        if let Some((min_x, min_y, max_x, max_y)) = bounds {
            if cx < min_x || cx > max_x || cy < min_y || cy > max_y {
                return Err(ActuationError::OutOfBounds(cx, cy));
            }
        }
        let _busy = MouseBusyGuard::acquire(&self.killswitch);
        self.move_absolute(x, y).await?;
        tokio::time::sleep(Duration::from_millis(self.cfg.click_settle_delay_ms)).await;
        let hex = mouse_button_hex(button, "click");
        if clicks >= 2 {
            self.run_ydotool(&["click", "--repeat", "2", "--next-delay", "50", hex])
                .await
        } else {
            self.run_ydotool(&["click", hex]).await
        }
    }

    pub async fn click_element(
        &self,
        snapshot: &UISnapshot,
        element_id: u32,
        button: MouseButton,
        clicks: u8,
    ) -> Result<(), ActuationError> {
        let el = snapshot
            .get_element(element_id)
            .ok_or(ActuationError::ElementNotFound(element_id))?;
        self.click_xy(el.cx, el.cy, button, clicks, None).await
    }

    pub async fn drag_xy(
        &self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        button: MouseButton,
        steps: u32,
        duration_ms: u64,
    ) -> Result<(), ActuationError> {
        let _busy = MouseBusyGuard::acquire(&self.killswitch);
        self.move_absolute(x1, y1).await?;
        let down = mouse_button_hex(button, "down");
        let up = mouse_button_hex(button, "up");
        self.run_ydotool(&["click", down]).await?;

        let steps = steps.max(1);
        let step_sleep = Duration::from_millis((duration_ms / steps as u64).max(5));
        let mut drag_res = Ok(());
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let ix = x1 + ((x2 - x1) as f64 * t).round() as i32;
            let iy = y1 + ((y2 - y1) as f64 * t).round() as i32;
            if let Err(e) = self.move_absolute(ix, iy).await {
                drag_res = Err(e);
                break;
            }
            tokio::time::sleep(step_sleep).await;
        }
        let _ = self.run_ydotool(&["click", up]).await;
        drag_res
    }

    pub async fn scroll(
        &self,
        x: i32,
        y: i32,
        direction: ScrollDirection,
        amount: i32,
    ) -> Result<(), ActuationError> {
        let amt = amount.clamp(1, 10);
        let (dx, dy) = match direction {
            ScrollDirection::Up => (0, amt),
            ScrollDirection::Down => (0, -amt),
            ScrollDirection::Left => (-amt, 0),
            ScrollDirection::Right => (amt, 0),
        };
        let _busy = MouseBusyGuard::acquire(&self.killswitch);
        self.move_absolute(x, y).await?;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let dxs = dx.to_string();
        let dys = dy.to_string();
        self.run_ydotool(&["mousemove", "-w", "--", &dxs, &dys])
            .await
    }

    pub async fn hotkey(&self, keys: &[String]) -> Result<(), ActuationError> {
        if self.ydotool_socket_exists() {
            let seq = resolve_hotkey_sequence(keys)
                .map_err(|e| ActuationError::InvalidArgs(e.to_string()))?;
            let mut args = vec!["key"];
            let refs: Vec<&str> = seq.iter().map(|s| s.as_str()).collect();
            args.extend(refs);
            let res = self.run_ydotool(&args).await;
            if res.is_ok() {
                return Ok(());
            }
            self.release_all_modifiers().await;
        }
        // Hyprland/wlroots native fallback via `wtype`
        let mut wargs = Vec::new();
        let mut mods = Vec::new();
        for k in keys {
            match k.to_lowercase().as_str() {
                "ctrl" | "control" => {
                    mods.push("ctrl");
                    wargs.push("-M".to_string());
                    wargs.push("ctrl".to_string());
                }
                "shift" => {
                    mods.push("shift");
                    wargs.push("-M".to_string());
                    wargs.push("shift".to_string());
                }
                "alt" => {
                    mods.push("alt");
                    wargs.push("-M".to_string());
                    wargs.push("alt".to_string());
                }
                "super" | "meta" | "win" => {
                    mods.push("logo");
                    wargs.push("-M".to_string());
                    wargs.push("logo".to_string());
                }
                "enter" | "return" => {
                    wargs.push("-k".to_string());
                    wargs.push("Return".to_string());
                }
                "esc" | "escape" => {
                    wargs.push("-k".to_string());
                    wargs.push("Escape".to_string());
                }
                "tab" => {
                    wargs.push("-k".to_string());
                    wargs.push("Tab".to_string());
                }
                "backspace" => {
                    wargs.push("-k".to_string());
                    wargs.push("BackSpace".to_string());
                }
                other => {
                    wargs.push("-k".to_string());
                    wargs.push(other.to_string());
                }
            }
        }
        for m in mods.into_iter().rev() {
            wargs.push("-m".to_string());
            wargs.push(m.to_string());
        }
        self.run_wtype(&wargs).await
    }

    pub async fn type_text(
        &self,
        text: &str,
        active_app_class: &str,
        snapshot: Option<&UISnapshot>,
        element_id: Option<u32>,
        clear_first: bool,
        submit: bool,
    ) -> Result<(), ActuationError> {
        if let (Some(snap), Some(eid)) = (snapshot, element_id) {
            self.click_element(snap, eid, MouseButton::Left, 1).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        if clear_first {
            self.hotkey(&["ctrl".to_string(), "a".to_string()]).await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
            self.hotkey(&["backspace".to_string()]).await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        if should_use_direct_ascii_type(text, &self.cfg) {
            let mut typed = false;
            if self.ydotool_socket_exists() {
                typed = self
                    .run_ydotool(&["type", "--key-delay", "2", "--key-hold", "2", "--", text])
                    .await
                    .is_ok();
            }
            if !typed {
                // Hyprland/wlroots native fallback via `wtype`
                self.run_wtype(&["--".to_string(), text.to_string()]).await?;
            }
        } else {
            let prev_clip = capture_clipboard_best_effort().await;
            let copy_res = set_clipboard_utf8(text).await;
            if let Err(e) = copy_res {
                if let Some(prev) = prev_clip {
                    let _ = set_clipboard_bytes(&prev).await;
                }
                return Err(ActuationError::CommandFailed(format!("wl-copy failed: {e}")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            let paste_res = if is_terminal_class(active_app_class) {
                self.hotkey(&["ctrl".to_string(), "shift".to_string(), "v".to_string()])
                    .await
            } else {
                self.hotkey(&["ctrl".to_string(), "v".to_string()]).await
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(prev) = prev_clip {
                let _ = set_clipboard_bytes(&prev).await;
            }
            paste_res?;
        }

        if submit {
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.hotkey(&["enter".to_string()]).await?;
        }
        Ok(())
    }

    pub async fn launch_app(&self, command: &str) -> Result<(), ActuationError> {
        self.killswitch.check()?;
        let parts: Vec<&str> = command.split_whitespace().collect();
        if parts.is_empty() {
            return Err(ActuationError::InvalidArgs("empty launch_app command".to_string()));
        }
        let is_kde = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("kde");
        if is_kde {
            // Use kstart on KDE Plasma so KWin lifts focus-stealing prevention and shows the window.
            for launcher in ["kstart", "kstart5"] {
                if Command::new(launcher)
                    .arg("--")
                    .args(&parts)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .is_ok()
                {
                    return Ok(());
                }
            }
        }
        let mut cmd = Command::new(parts[0]);
        cmd.args(&parts[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()
            .map_err(|e| ActuationError::CommandFailed(format!("launch_app failed: {e}")))?;
        Ok(())
    }
}

async fn capture_clipboard_best_effort() -> Option<Vec<u8>> {
    let out = tokio::time::timeout(
        Duration::from_millis(300),
        Command::new("wl-paste").arg("--no-newline").output(),
    )
    .await
    .ok()?
    .ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

async fn set_clipboard_utf8(text: &str) -> std::io::Result<()> {
    set_clipboard_bytes(text.as_bytes()).await
}

async fn set_clipboard_bytes(bytes: &[u8]) -> std::io::Result<()> {
    let mut child = Command::new("wl-copy")
        .args(["--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bytes).await?;
        stdin.shutdown().await?;
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_vs_unicode_branch_and_calibration() {
        let cfg = ActuationConfig::default();
        assert!(should_use_direct_ascii_type("hello world 123", &cfg));
        assert!(!should_use_direct_ascii_type("こんにちは", &cfg));
        assert!(!should_use_direct_ascii_type("line1\nline2", &cfg));
        assert!(!should_use_direct_ascii_type(&"a".repeat(81), &cfg));

        let cal = ActuationConfig {
            scale_x: 0.5,
            scale_y: 0.5,
            offset_x: 10,
            offset_y: 20,
            ..Default::default()
        };
        assert_eq!(apply_calibration(100, 200, &cal), (55, 110));
    }
}
