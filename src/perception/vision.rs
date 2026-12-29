//! Vision fallback pipeline (`grim` on Hyprland, `spectacle` on KDE Plasma 6) + Lanczos resize + SoM/grid overlay.

use crate::config::VisionConfig;
use crate::types::{CompositorType, UIElement, VisionFrame, WindowInfo};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, Rgb, RgbImage};
use std::path::PathBuf;
use std::time::Instant;
use tokio::process::Command;

/// Downscale PNG bytes via Lanczos3, optionally draw SoM boxes or 0..1000 grid, encode JPEG + base64 URI.
pub fn process_screenshot_bytes(
    raw_png: &[u8],
    win: &WindowInfo,
    elements: &[UIElement],
    cfg: &VisionConfig,
    capture_ms: u64,
) -> Result<VisionFrame> {
    let img = image::load_from_memory(raw_png).context("Failed decoding screenshot PNG")?;
    let (orig_w, orig_h) = img.dimensions();

    let max_dim = cfg.max_dim_s2.max(256);
    let resized: DynamicImage = if orig_w > max_dim || orig_h > max_dim {
        img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        img
    };

    let mut rgb: RgbImage = resized.to_rgb8();
    let (sw, sh) = rgb.dimensions();

    if cfg.draw_som_overlay && !elements.is_empty() && win.width > 0 && win.height > 0 {
        let sx = sw as f64 / win.width as f64;
        let sy = sh as f64 / win.height as f64;
        let magenta = Rgb([235, 30, 210]);
        for el in elements {
            let x0 = (((el.x - win.x) as f64) * sx).round().clamp(0.0, (sw - 1) as f64) as u32;
            let y0 = (((el.y - win.y) as f64) * sy).round().clamp(0.0, (sh - 1) as f64) as u32;
            let x1 = (((el.x - win.x + el.width) as f64) * sx)
                .round()
                .clamp(0.0, (sw - 1) as f64) as u32;
            let y1 = (((el.y - win.y + el.height) as f64) * sy)
                .round()
                .clamp(0.0, (sh - 1) as f64) as u32;
            draw_rect_outline(&mut rgb, x0, y0, x1, y1, magenta);
        }
    } else if cfg.draw_grid_when_empty && elements.is_empty() {
        for step in 1..10 {
            let gx = (sw * step) / 10;
            let gy = (sh * step) / 10;
            for y in 0..sh {
                blend_pixel(&mut rgb, gx.min(sw - 1), y, Rgb([0, 220, 255]), 0.18);
            }
            for x in 0..sw {
                blend_pixel(&mut rgb, x, gy.min(sh - 1), Rgb([0, 220, 255]), 0.18);
            }
        }
    }

    let mut jpeg_buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, cfg.jpeg_quality.clamp(40, 95));
    encoder
        .encode_image(&rgb)
        .context("Failed encoding vision fallback JPEG")?;

    let jpeg_b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_buf);
    let data_uri = format!("data:image/jpeg;base64,{jpeg_b64}");

    Ok(VisionFrame {
        jpeg_b64,
        data_uri,
        orig_width: orig_w,
        orig_height: orig_h,
        scaled_width: sw,
        scaled_height: sh,
        origin_x: win.x,
        origin_y: win.y,
        logical_width: win.width.max(1),
        logical_height: win.height.max(1),
        capture_ms,
    })
}

fn draw_rect_outline(img: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, color: Rgb<u8>) {
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    for x in x0..=x1 {
        img.put_pixel(x, y0, color);
        img.put_pixel(x, y1, color);
    }
    for y in y0..=y1 {
        img.put_pixel(x0, y, color);
        img.put_pixel(x1, y, color);
    }
}

fn blend_pixel(img: &mut RgbImage, x: u32, y: u32, color: Rgb<u8>, alpha: f32) {
    let p = img.get_pixel(x, y);
    let inv = 1.0 - alpha;
    let r = (p[0] as f32 * inv + color[0] as f32 * alpha) as u8;
    let g = (p[1] as f32 * inv + color[1] as f32 * alpha) as u8;
    let b = (p[2] as f32 * inv + color[2] as f32 * alpha) as u8;
    img.put_pixel(x, y, Rgb([r, g, b]));
}

/// Back-project Qwen4/Dexter normalized `[0..1000]` screenshot coordinates to global logical desktop coordinates.
pub fn backproject_normalized_xy(nx: i32, ny: i32, frame: &VisionFrame) -> (i32, i32) {
    let cx = nx.clamp(0, 1000) as f64 / 1000.0;
    let cy = ny.clamp(0, 1000) as f64 / 1000.0;
    let max_x = (frame.logical_width - 1).max(0);
    let max_y = (frame.logical_height - 1).max(0);
    let sx = frame.origin_x + ((cx * frame.logical_width as f64).round() as i32).clamp(0, max_x);
    let sy = frame.origin_y + ((cy * frame.logical_height as f64).round() as i32).clamp(0, max_y);
    (sx, sy)
}

/// Capture active window screenshot using `grim` (Hyprland) or `spectacle` (KDE Plasma 6).
pub async fn capture_window_vision(
    win: &WindowInfo,
    elements: &[UIElement],
    cfg: &VisionConfig,
) -> Result<VisionFrame> {
    let started = Instant::now();
    let mut effective_win = win.clone();
    let raw_png = match win.compositor {
        CompositorType::Hyprland => {
            let geom = format!("{},{} {}x{}", win.x, win.y, win.width, win.height);
            let out = Command::new("grim")
                .args(["-t", "jpeg", "-q", "72", "-g", &geom, "-"])
                .output()
                .await
                .context("Failed executing grim")?;
            if out.status.success() && !out.stdout.is_empty() {
                out.stdout
            } else {
                effective_win.x = win.monitor_x;
                effective_win.y = win.monitor_y;
                effective_win.width = win.monitor_width.max(1);
                effective_win.height = win.monitor_height.max(1);
                let fallback = Command::new("grim")
                    .args(["-t", "jpeg", "-q", "72", "-o", &win.monitor_name, "-"])
                    .output()
                    .await
                    .context("grim monitor fallback failed")?;
                if !fallback.status.success() {
                    bail!("grim capture failed");
                }
                fallback.stdout
            }
        }
        CompositorType::KdePlasma => {
            let tmp = PathBuf::from(&cfg.kde_shm_dir)
                .join(format!("skycrash_{}.jpg", uuid::Uuid::new_v4()));
            let tmp_str = tmp.to_string_lossy().to_string();
            // Never screenshot Sky Crash's own HUD/Console window — capture full screen instead!
            let is_self = win.app_class.to_ascii_lowercase().contains("sky-crash")
                || win.title.to_ascii_lowercase().contains("sky crash");
            let mode = if is_self {
                effective_win.x = win.monitor_x;
                effective_win.y = win.monitor_y;
                effective_win.width = win.monitor_width.max(1);
                effective_win.height = win.monitor_height.max(1);
                "-f"
            } else {
                "-a"
            };
            let status = Command::new("spectacle")
                .args(["-b", "-n", mode, "-o", &tmp_str])
                .status()
                .await
                .context("Failed executing spectacle")?;
            let bytes = if status.success() {
                tokio::fs::read(&tmp).await
            } else {
                Err(std::io::Error::other("spectacle exited non-zero"))
            };
            let _ = tokio::fs::remove_file(&tmp).await;
            bytes.context("Failed reading spectacle screenshot from /dev/shm")?
        }
    };

    let capture_ms = started.elapsed().as_millis() as u64;
    process_screenshot_bytes(&raw_png, &effective_win, elements, cfg, capture_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    #[test]
    fn downscales_png_and_backprojects_normalized_coords() {
        let img = RgbaImage::from_pixel(2048, 1024, Rgba([30, 40, 50, 255]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();

        let win = WindowInfo {
            compositor: CompositorType::Hyprland,
            window_id: "0x1".to_string(),
            pid: 1,
            app_class: "canvas".to_string(),
            title: "Canvas".to_string(),
            x: 200,
            y: 100,
            width: 1000,
            height: 500,
            scale: 1.0,
            monitor_name: "DP-1".to_string(),
            monitor_x: 0,
            monitor_y: 0,
            monitor_width: 1920,
            monitor_height: 1080,
            is_fullscreen: false,
        };
        let cfg = VisionConfig::default();
        let frame = process_screenshot_bytes(&png_bytes, &win, &[], &cfg, 42).unwrap();
        assert_eq!(frame.scaled_width, 768);
        assert_eq!(frame.scaled_height, 384);
        assert!(frame.data_uri.starts_with("data:image/jpeg;base64,"));
        assert_eq!(backproject_normalized_xy(500, 500, &frame), (700, 350));
    }
}
