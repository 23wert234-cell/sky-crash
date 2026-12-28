//! Wayland compositor geometry & focus adapters (Hyprland + KDE Plasma 6).

pub mod hyprland;
pub mod kde_plasma;

use crate::config::SkyCrashConfig;
use crate::types::{CompositorType, WindowInfo};
use anyhow::{bail, Result};
use async_trait::async_trait;

#[async_trait]
pub trait CompositorAdapter: Send + Sync {
    async fn get_active_window(&self) -> Result<WindowInfo>;
    async fn list_windows(&self) -> Result<Vec<WindowInfo>>;
    async fn focus_window(&self, query: &str) -> Result<bool>;
    async fn get_cursor_pos(&self) -> Result<Option<(i32, i32)>>;
    fn compositor_type(&self) -> CompositorType;
}

pub fn detect_compositor(override_val: &str) -> Result<CompositorType> {
    match override_val.to_lowercase().as_str() {
        "hyprland" => return Ok(CompositorType::Hyprland),
        "kde_plasma" | "kde" | "plasma" => return Ok(CompositorType::KdePlasma),
        "auto" | "" => {}
        other => bail!("Unknown compositor override: {other:?}"),
    }
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        return Ok(CompositorType::Hyprland);
    }
    let xdg = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    if xdg.contains("hyprland") {
        return Ok(CompositorType::Hyprland);
    }
    if xdg.contains("kde")
        || std::env::var("KDE_FULL_SESSION")
            .map(|s| s == "true")
            .unwrap_or(false)
    {
        return Ok(CompositorType::KdePlasma);
    }
    bail!(
        "Unsupported Wayland compositor. Supported: Hyprland, KDE Plasma 6. XDG_CURRENT_DESKTOP={xdg:?}"
    )
}

pub fn create_compositor_adapter(cfg: &SkyCrashConfig) -> Result<Box<dyn CompositorAdapter>> {
    match detect_compositor(&cfg.general.compositor)? {
        CompositorType::Hyprland => Ok(Box::new(hyprland::HyprlandAdapter::new())),
        CompositorType::KdePlasma => Ok(Box::new(kde_plasma::KDEPlasmaAdapter::new())),
    }
}
