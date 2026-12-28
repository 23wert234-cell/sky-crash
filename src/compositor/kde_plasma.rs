//! KDE Plasma 6 Wayland compositor adapter using KWin Scripting D-Bus (`zbus`) + `kdotool` fallback.

use crate::compositor::CompositorAdapter;
use crate::types::{CompositorType, WindowInfo};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use zbus::{interface, Connection};

const BRIDGE_SERVICE: &str = "org.skycrash.KWinBridge";
const BRIDGE_PATH: &str = "/Bridge";

struct KWinBridgeReceiver {
    payload: Arc<Mutex<Option<String>>>,
    notify: Arc<Notify>,
}

#[interface(name = "org.skycrash.KWinBridge")]
impl KWinBridgeReceiver {
    async fn report_state(&self, payload_json: String) {
        *self.payload.lock().await = Some(payload_json);
        self.notify.notify_one();
    }
}

pub struct KDEPlasmaAdapter;

impl KDEPlasmaAdapter {
    pub fn new() -> Self {
        Self
    }

    fn runtime_script_path(name: &str) -> PathBuf {
        let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
        PathBuf::from(dir).join(name)
    }

    async fn run_kwin_script(&self, filename: &str, plugin_name: &str, js_code: &str) -> Result<Option<String>> {
        let script_path = Self::runtime_script_path(filename);
        tokio::fs::write(&script_path, js_code)
            .await
            .context("Failed writing KWin JS script")?;

        let payload_slot = Arc::new(Mutex::new(None));
        let notify = Arc::new(Notify::new());
        let receiver = KWinBridgeReceiver {
            payload: payload_slot.clone(),
            notify: notify.clone(),
        };

        let conn = Connection::session()
            .await
            .context("Failed connecting to session D-Bus")?;
        let _ = conn.object_server().at(BRIDGE_PATH, receiver).await;
        let _ = conn.request_name(BRIDGE_SERVICE).await;

        let scripting_proxy = zbus::Proxy::new(
            &conn,
            "org.kde.KWin",
            "/Scripting",
            "org.kde.kwin.Scripting",
        )
        .await?;

        let path_str = script_path.to_string_lossy().to_string();
        let script_id: i32 = scripting_proxy
            .call("loadScript", &(path_str.as_str(), plugin_name))
            .await
            .context("org.kde.kwin.Scripting.loadScript failed")?;

        let script_obj = format!("/Scripting/Script{script_id}");
        let script_proxy = zbus::Proxy::new(
            &conn,
            "org.kde.KWin",
            script_obj.as_str(),
            "org.kde.kwin.Script",
        )
        .await?;
        let _: () = script_proxy.call("run", &()).await?;

        let _ = tokio::time::timeout(Duration::from_millis(250), notify.notified()).await;
        let _: Result<bool, _> = scripting_proxy.call("unloadScript", &(plugin_name,)).await;

        let result = payload_slot.lock().await.take();
        Ok(result)
    }
}

impl Default for KDEPlasmaAdapter {
    fn default() -> Self {
        Self::new()
    }
}

pub fn parse_kwin_payload(payload: &Value) -> Result<WindowInfo> {
    if payload.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        bail!("KWin reported no active window");
    }
    Ok(WindowInfo {
        compositor: CompositorType::KdePlasma,
        window_id: payload
            .get("window_id")
            .and_then(|v| v.as_str())
            .unwrap_or("kwin-active")
            .to_string(),
        pid: payload.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        app_class: payload
            .get("app_class")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase(),
        title: payload
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        x: payload.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        y: payload.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        width: payload.get("width").and_then(|v| v.as_i64()).unwrap_or(1920) as i32,
        height: payload.get("height").and_then(|v| v.as_i64()).unwrap_or(1080) as i32,
        scale: payload.get("scale").and_then(|v| v.as_f64()).unwrap_or(1.0),
        monitor_name: payload
            .get("monitor_name")
            .and_then(|v| v.as_str())
            .unwrap_or("default")
            .to_string(),
        monitor_x: payload.get("monitor_x").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        monitor_y: payload.get("monitor_y").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        monitor_width: payload
            .get("monitor_width")
            .and_then(|v| v.as_i64())
            .unwrap_or(1920) as i32,
        monitor_height: payload
            .get("monitor_height")
            .and_then(|v| v.as_i64())
            .unwrap_or(1080) as i32,
        is_fullscreen: payload
            .get("is_fullscreen")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    })
}

const KWIN_ACTIVE_JS: &str = r#"(function () {
    var w = workspace.activeWindow;
    var payload;
    if (!w) {
        payload = { ok: false };
    } else {
        var g = w.frameGeometry;
        var out = w.output;
        var og = out ? out.geometry : { x: 0, y: 0, width: 1920, height: 1080 };
        payload = {
            ok: true,
            window_id: String(w.internalId),
            pid: Number(w.pid),
            app_class: String(w.resourceClass || w.resourceName || "").toLowerCase(),
            title: String(w.caption || ""),
            x: Math.round(g.x),
            y: Math.round(g.y),
            width: Math.round(g.width),
            height: Math.round(g.height),
            scale: Number(out && out.scale ? out.scale : 1.0),
            monitor_name: String(out && out.name ? out.name : "default"),
            monitor_x: Math.round(og.x),
            monitor_y: Math.round(og.y),
            monitor_width: Math.round(og.width),
            monitor_height: Math.round(og.height),
            is_fullscreen: Boolean(w.fullScreen)
        };
    }
    callDBus("org.skycrash.KWinBridge", "/Bridge", "org.skycrash.KWinBridge", "ReportState", JSON.stringify(payload));
})();"#;

#[async_trait]
impl CompositorAdapter for KDEPlasmaAdapter {
    async fn get_active_window(&self) -> Result<WindowInfo> {
        if let Ok(Some(raw)) = self
            .run_kwin_script("skycrash_kwin_query.js", "skycrash_query", KWIN_ACTIVE_JS)
            .await
        {
            let v: Value = serde_json::from_str(&raw)?;
            return parse_kwin_payload(&v);
        }

        // Fallback via kdotool if installed
        if let Ok(out) = Command::new("kdotool").arg("getactivewindow").output().await {
            if out.status.success() {
                let wid = String::from_utf8_lossy(&out.stdout).trim().to_string();
                return Ok(WindowInfo {
                    compositor: CompositorType::KdePlasma,
                    window_id: wid,
                    pid: 0,
                    app_class: String::new(),
                    title: String::new(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    monitor_name: "default".to_string(),
                    monitor_x: 0,
                    monitor_y: 0,
                    monitor_width: 1920,
                    monitor_height: 1080,
                    is_fullscreen: false,
                });
            }
        }

        bail!("Failed to query KDE Plasma 6 active window via KWin D-Bus or kdotool")
    }

    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let win = self.get_active_window().await?;
        Ok(vec![win])
    }

    async fn focus_window(&self, query: &str) -> Result<bool> {
        let escaped = query.replace('\\', "\\\\").replace('"', "\\\"").to_lowercase();
        let js = format!(
            r#"(function () {{
    var q = "{escaped}";
    var list = workspace.windowList();
    var ok = false;
    for (var i = 0; i < list.length; i++) {{
        var w = list[i];
        var cls = String(w.resourceClass || "").toLowerCase();
        var cap = String(w.caption || "").toLowerCase();
        if (cls.indexOf(q) !== -1 || cap.indexOf(q) !== -1) {{
            workspace.activeWindow = w;
            ok = true;
            break;
        }}
    }}
    callDBus("org.skycrash.KWinBridge", "/Bridge", "org.skycrash.KWinBridge", "ReportState", JSON.stringify({{ok: ok}}));
}})();"#
        );
        if let Ok(Some(raw)) = self
            .run_kwin_script("skycrash_kwin_focus.js", "skycrash_focus", &js)
            .await
        {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return Ok(v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false));
            }
        }
        Ok(false)
    }

    async fn get_cursor_pos(&self) -> Result<Option<(i32, i32)>> {
        Ok(None)
    }

    fn compositor_type(&self) -> CompositorType {
        CompositorType::KdePlasma
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_kwin_bridge_payload() {
        let v = json!({
            "ok": true,
            "window_id": "{uuid-1}",
            "pid": 1234,
            "app_class": "Dolphin",
            "title": "Home — Dolphin",
            "x": 100,
            "y": 80,
            "width": 1200,
            "height": 800,
            "scale": 1.25,
            "monitor_name": "eDP-1",
            "monitor_x": 0,
            "monitor_y": 0,
            "monitor_width": 1920,
            "monitor_height": 1080,
            "is_fullscreen": false
        });
        let win = parse_kwin_payload(&v).unwrap();
        assert_eq!(win.compositor, CompositorType::KdePlasma);
        assert_eq!(win.app_class, "dolphin");
        assert_eq!(win.scale, 1.25);
    }
}
