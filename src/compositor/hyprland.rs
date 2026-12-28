//! Hyprland Wayland compositor adapter via `hyprctl -j`.

use crate::compositor::CompositorAdapter;
use crate::types::{CompositorType, WindowInfo};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::RwLock;

pub struct HyprlandAdapter {
    monitors_cache: RwLock<Option<(Instant, Vec<Value>)>>,
}

impl HyprlandAdapter {
    pub fn new() -> Self {
        Self {
            monitors_cache: RwLock::new(None),
        }
    }

    async fn run_hyprctl_json(&self, args: &[&str]) -> Result<Value> {
        let out = Command::new("hyprctl")
            .arg("-j")
            .args(args)
            .output()
            .await
            .context("Failed executing hyprctl")?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("hyprctl {:?} failed: {err}", args);
        }
        serde_json::from_slice(&out.stdout).context("Failed parsing hyprctl JSON")
    }

    async fn get_monitors(&self) -> Result<Vec<Value>> {
        {
            let guard = self.monitors_cache.read().await;
            if let Some((ts, ref cached)) = *guard {
                if ts.elapsed() < Duration::from_secs(2) {
                    return Ok(cached.clone());
                }
            }
        }
        let val = self.run_hyprctl_json(&["monitors"]).await?;
        let arr = val.as_array().cloned().unwrap_or_default();
        *self.monitors_cache.write().await = Some((Instant::now(), arr.clone()));
        Ok(arr)
    }
}

impl Default for HyprlandAdapter {
    fn default() -> Self {
        Self::new()
    }
}

pub fn parse_hyprland_active_window(active: &Value, monitors: &[Value]) -> Result<WindowInfo> {
    let address = active
        .get("address")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .context("Hyprland activewindow has no address (no focused window)")?;
    let pid = active.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let app_class = active
        .get("class")
        .or_else(|| active.get("initialClass"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let title = active
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let x = active.pointer("/at/0").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let y = active.pointer("/at/1").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let width = active
        .pointer("/size/0")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    let height = active
        .pointer("/size/1")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    let is_fullscreen = active
        .get("fullscreen")
        .and_then(|v| v.as_i64().map(|n| n != 0).or_else(|| v.as_bool()))
        .unwrap_or(false);
    let mon_id = active.get("monitor").and_then(|v| v.as_i64());

    let mon = mon_id
        .and_then(|id| monitors.iter().find(|m| m.get("id").and_then(|v| v.as_i64()) == Some(id)))
        .or_else(|| monitors.first());

    let scale = mon
        .and_then(|m| m.get("scale").and_then(|v| v.as_f64()))
        .filter(|s| *s > 0.0)
        .unwrap_or(1.0);
    let monitor_name = mon
        .and_then(|m| m.get("name").and_then(|v| v.as_str()))
        .unwrap_or("default")
        .to_string();
    let monitor_x = mon
        .and_then(|m| m.get("x").and_then(|v| v.as_i64()))
        .unwrap_or(0) as i32;
    let monitor_y = mon
        .and_then(|m| m.get("y").and_then(|v| v.as_i64()))
        .unwrap_or(0) as i32;
    let monitor_width = mon
        .and_then(|m| m.get("width").and_then(|v| v.as_f64()))
        .map(|w| (w / scale).round() as i32)
        .unwrap_or(1920);
    let monitor_height = mon
        .and_then(|m| m.get("height").and_then(|v| v.as_f64()))
        .map(|h| (h / scale).round() as i32)
        .unwrap_or(1080);

    Ok(WindowInfo {
        compositor: CompositorType::Hyprland,
        window_id: address.to_string(),
        pid,
        app_class,
        title,
        x,
        y,
        width,
        height,
        scale,
        monitor_name,
        monitor_x,
        monitor_y,
        monitor_width,
        monitor_height,
        is_fullscreen,
    })
}

pub fn parse_hyprland_clients(clients: &[Value], monitors: &[Value]) -> Vec<WindowInfo> {
    clients
        .iter()
        .filter_map(|c| parse_hyprland_active_window(c, monitors).ok())
        .collect()
}

pub fn parse_cursorpos(raw: &str) -> Option<(i32, i32)> {
    let mut parts = raw.trim().split(',');
    let x = parts.next()?.trim().parse::<i32>().ok()?;
    let y = parts.next()?.trim().parse::<i32>().ok()?;
    Some((x, y))
}

#[async_trait]
impl CompositorAdapter for HyprlandAdapter {
    async fn get_active_window(&self) -> Result<WindowInfo> {
        let active = self.run_hyprctl_json(&["activewindow"]).await?;
        let monitors = self.get_monitors().await.unwrap_or_default();
        parse_hyprland_active_window(&active, &monitors)
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let clients = self.run_hyprctl_json(&["clients"]).await?;
        let monitors = self.get_monitors().await.unwrap_or_default();
        Ok(parse_hyprland_clients(
            clients.as_array().map(|a| a.as_slice()).unwrap_or(&[]),
            &monitors,
        ))
    }

    async fn focus_window(&self, query: &str) -> Result<bool> {
        let q = query.trim().to_lowercase();
        let windows = self.list_windows().await?;
        let target = windows.into_iter().find(|w| {
            w.window_id.to_lowercase() == q
                || w.app_class.contains(&q)
                || w.title.to_lowercase().contains(&q)
        });
        let Some(win) = target else {
            return Ok(false);
        };
        let status = Command::new("hyprctl")
            .args(["dispatch", "focuswindow", &format!("address:{}", win.window_id)])
            .status()
            .await
            .context("hyprctl dispatch focuswindow failed")?;
        Ok(status.success())
    }

    async fn get_cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        let out = Command::new("hyprctl")
            .arg("cursorpos")
            .output()
            .await
            .context("hyprctl cursorpos failed")?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(parse_cursorpos(&String::from_utf8_lossy(&out.stdout)))
    }

    fn compositor_type(&self) -> CompositorType {
        CompositorType::Hyprland
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_hyprland_active_window_and_cursor() {
        let active = json!({
            "address": "0x55a1",
            "pid": 4242,
            "class": "Firefox",
            "title": "GitHub",
            "at": [960, 0],
            "size": [960, 1080],
            "monitor": 1,
            "fullscreen": 0
        });
        let monitors = vec![json!({
            "id": 1,
            "name": "DP-1",
            "x": 0,
            "y": 0,
            "width": 3840,
            "height": 2160,
            "scale": 2.0
        })];
        let win = parse_hyprland_active_window(&active, &monitors).unwrap();
        assert_eq!(win.app_class, "firefox");
        assert_eq!(win.x, 960);
        assert_eq!(win.monitor_width, 1920);
        assert_eq!(win.scale, 2.0);
        assert_eq!(parse_cursorpos("412, 290\n"), Some((412, 290)));
    }
}
