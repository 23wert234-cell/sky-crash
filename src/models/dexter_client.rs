//! HTTP client for `WaveCut/Dexter-1-0.8B-NInfer-all` (`/v1/step` Vision-Language-Action motor).
//!
//! Sends the exact NInfer-verified `/v1/step` JSON schema:
//! `{ "session_id": "...", "instruction": "...", "observations": [{ "state": [0,0,0,0,0], "t": ..., "frame": "<raw b64 JPEG>" }] }`
//! with frames resized to the server's exact supported grids (`960x512`, `896x544`, `864x576`, `800x608`),
//! and parses NInfer's `rows: [[x, y, left, right, scroll], ...]` + `step_status` response.

use crate::config::DexterConfig;
use crate::types::{ToolCall, VisionFrame};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum DexterDecision {
    Move {
        x: i32,
        y: i32,
        confidence: f64,
    },
    Click {
        x: i32,
        y: i32,
        button: &'static str,
        double_click: bool,
        confidence: f64,
    },
    Scroll {
        direction: &'static str,
        amount: i32,
        confidence: f64,
    },
    Done {
        confidence: f64,
    },
    None,
}

#[derive(Debug, Clone)]
pub struct DexterClient {
    http: reqwest::Client,
    cfg: DexterConfig,
    session_id: String,
    step_ms: Arc<AtomicU64>,
    last_xy: Arc<Mutex<(f64, f64)>>,
}

impl DexterClient {
    pub fn new(cfg: DexterConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(400))
            .timeout(Duration::from_secs_f64(cfg.timeout_s.max(3.0)))
            .tcp_nodelay(true)
            .build()
            .context("Failed to build reqwest client for Dexter")?;
        let session_id = format!("skycrash-{}", uuid::Uuid::new_v4());
        Ok(Self {
            http,
            cfg,
            session_id,
            step_ms: Arc::new(AtomicU64::new(0)),
            last_xy: Arc::new(Mutex::new((0.5, 0.5))),
        })
    }

    pub fn config(&self) -> &DexterConfig {
        &self.cfg
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn base(&self) -> &str {
        self.cfg.base_url.trim_end_matches('/')
    }

    pub async fn health(&self) -> bool {
        if self.base().is_empty() {
            return false;
        }
        for path in ["/health", "/v1/models", "/"] {
            let url = format!("{}{path}", self.base());
            if let Ok(resp) = self.http.get(&url).send().await {
                if resp.status().is_success() {
                    return true;
                }
            }
        }
        false
    }

    /// Ask Dexter-1-0.8B (`POST /v1/step`) for the next low-level mouse action on `frame`.
    pub async fn predict_action(
        &self,
        instruction: &str,
        frame: &VisionFrame,
    ) -> Result<(DexterDecision, u64)> {
        let url = format!("{}/v1/step", self.base());
        let raw_b64 = encode_frame_for_dexter_grid(frame)?;
        let prev_ms = self.step_ms.fetch_add(1000, Ordering::Relaxed);
        let t_sec = (prev_ms as f64) / 1000.0;
        let (lx, ly) = self.last_xy.lock().map(|g| *g).unwrap_or((0.5, 0.5));

        let body = json!({
            "session_id": self.session_id,
            "instruction": instruction,
            "observations": [
                {
                    "state": [lx, ly, 0, 0, 0],
                    "t": t_sec,
                    "frame": raw_b64
                }
            ]
        });

        let started = Instant::now();
        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("Dexter HTTP request failed ({url})"))?;
        if !resp.status().is_success() {
            let code = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Dexter failed ({code}): {text}");
        }
        let v: Value = resp.json().await.context("Dexter invalid JSON response")?;
        let latency_ms = started.elapsed().as_millis() as u64;
        if let Some(last) = v.get("rows").and_then(|r| r.as_array()).and_then(|a| a.last()) {
            if let Some(arr) = last.as_array() {
                if arr.len() >= 2 {
                    if let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64()) {
                        let nx = if x > 1.0 { x / 1000.0 } else { x };
                        let ny = if y > 1.0 { y / 1000.0 } else { y };
                        if let Ok(mut g) = self.last_xy.lock() {
                            *g = (nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0));
                        }
                    }
                }
            }
        }
        Ok((parse_dexter_response(&v), latency_ms))
    }

    /// Convert a `DexterDecision` into a Sky Crash `ToolCall` with normalized `[0..1000]` coords.
    /// `LiveDesktopBackend::execute_tool` performs the single back-projection to global pixels.
    pub fn to_tool_call(&self, dec: &DexterDecision, _frame: &VisionFrame) -> Option<ToolCall> {
        match dec {
            DexterDecision::Move {
                x,
                y,
                confidence,
            } if *confidence >= self.cfg.min_confidence => Some(ToolCall {
                tool: "move_mouse".to_string(),
                args: json!({
                    "x": x,
                    "y": y
                }),
            }),
            DexterDecision::Click {
                x,
                y,
                button,
                double_click,
                confidence,
            } if *confidence >= self.cfg.min_confidence => Some(ToolCall {
                tool: "click".to_string(),
                args: json!({
                    "x": x,
                    "y": y,
                    "button": button,
                    "double_click": double_click
                }),
            }),
            DexterDecision::Scroll {
                direction,
                amount,
                confidence,
            } if *confidence >= self.cfg.min_confidence => Some(ToolCall {
                tool: "scroll".to_string(),
                args: json!({
                    "direction": direction,
                    "amount": amount
                }),
            }),
            _ => None,
        }
    }
}

/// Choose the closest served Dexter grid for the given aspect ratio.
/// Served grids: `800x608`, `864x576`, `896x544`, `960x512`.
pub fn pick_dexter_grid(width: u32, height: u32) -> (u32, u32) {
    const GRIDS: [(u32, u32); 4] = [(800, 608), (864, 576), (896, 544), (960, 512)];
    let target_ar = (width.max(1) as f64) / (height.max(1) as f64);
    *GRIDS
        .iter()
        .min_by(|a, b| {
            let da = ((a.0 as f64 / a.1 as f64) - target_ar).abs();
            let db = ((b.0 as f64 / b.1 as f64) - target_ar).abs();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(&(896, 544))
}

fn encode_frame_for_dexter_grid(frame: &VisionFrame) -> Result<String> {
    let (gw, gh) = pick_dexter_grid(frame.logical_width.max(1) as u32, frame.logical_height.max(1) as u32);
    if frame.scaled_width == gw && frame.scaled_height == gh && !frame.jpeg_b64.is_empty() {
        return Ok(frame.jpeg_b64.clone());
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(&frame.jpeg_b64)
        .context("Failed decoding VisionFrame JPEG for Dexter")?;
    let img = image::load_from_memory(&raw).context("Failed parsing VisionFrame image for Dexter")?;
    let resized = img.resize_exact(gw, gh, FilterType::Triangle).to_rgb8();
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, 75);
    enc.encode_image(&resized)
        .context("Failed encoding Dexter grid JPEG")?;
    Ok(base64::engine::general_purpose::STANDARD.encode(&out))
}

/// Normalize coordinates from either `[0..1]` floats or `[0..1000]` ints into `[0..1000]`.
fn to_norm_1000(val: f64) -> i32 {
    if (0.0..=1.0).contains(&val) {
        (val * 1000.0).round().clamp(0.0, 1000.0) as i32
    } else {
        val.round().clamp(0.0, 1000.0) as i32
    }
}

/// Parse NInfer `Dexter-1` `/v1/step` responses (`rows` + `step_status`) and generic JSON fallbacks.
pub fn parse_dexter_response(v: &Value) -> DexterDecision {
    // 1. Native NInfer Dexter-1 format:
    // { "rows": [[x, y, left, right, scroll], ...], "step_status": "none" | "done" | ... }
    if let Some(rows) = v.get("rows").and_then(|r| r.as_array()) {
        let status = v
            .get("step_status")
            .and_then(|s| s.as_str())
            .unwrap_or("none")
            .to_ascii_lowercase();
        if matches!(status.as_str(), "done" | "complete" | "success" | "finished") {
            return DexterDecision::Done { confidence: 0.95 };
        }
        let mut last_xy: Option<(f64, f64)> = None;
        let mut left_presses = 0usize;
        let mut prev_left = false;
        let mut press_xy: Option<(f64, f64)> = None;
        let mut right_xy: Option<(f64, f64)> = None;
        let mut max_scroll: f64 = 0.0;

        for row in rows {
            let Some(arr) = row.as_array() else { continue };
            if arr.len() < 5 {
                continue;
            }
            let x = arr[0].as_f64().unwrap_or(0.0);
            let y = arr[1].as_f64().unwrap_or(0.0);
            let left = arr[2].as_f64().unwrap_or(0.0);
            let right = arr[3].as_f64().unwrap_or(0.0);
            let scroll = arr[4].as_f64().unwrap_or(0.0);
            last_xy = Some((x, y));

            let is_left = left > 0.5;
            if is_left && !prev_left {
                left_presses += 1;
                press_xy = Some((x, y));
            }
            prev_left = is_left;
            if right > 0.5 && right_xy.is_none() {
                right_xy = Some((x, y));
            }
            if scroll.abs() > max_scroll.abs() {
                max_scroll = scroll;
            }
        }

        if let Some((x, y)) = press_xy {
            return DexterDecision::Click {
                x: to_norm_1000(x),
                y: to_norm_1000(y),
                button: "left",
                double_click: left_presses >= 2,
                confidence: 0.9,
            };
        }
        if let Some((x, y)) = right_xy {
            return DexterDecision::Click {
                x: to_norm_1000(x),
                y: to_norm_1000(y),
                button: "right",
                double_click: false,
                confidence: 0.9,
            };
        }
        if max_scroll.abs() > 0.25 {
            return DexterDecision::Scroll {
                direction: if max_scroll < 0.0 { "down" } else { "up" },
                amount: 3,
                confidence: 0.85,
            };
        }
        // Steering trajectory without button press: move the cursor smoothly (DO NOT click!)
        // so the next ~1 FPS frame lets Dexter close in and press `left > 0.5` like trained.
        if let Some((x, y)) = last_xy {
            return DexterDecision::Move {
                x: to_norm_1000(x),
                y: to_norm_1000(y),
                confidence: 0.75,
            };
        }
        return DexterDecision::None;
    }

    // 2. Generic JSON fallback (`{action, x, y}` / `{gesture, pointer}`)
    let action = v
        .get("action")
        .or_else(|| v.get("gesture"))
        .or_else(|| v.get("type"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let confidence = v
        .get("confidence")
        .or_else(|| v.get("score"))
        .and_then(|n| n.as_f64())
        .unwrap_or(1.0);

    let xy = v
        .get("x")
        .and_then(|x| x.as_f64())
        .zip(v.get("y").and_then(|y| y.as_f64()))
        .or_else(|| {
            let arr = v.get("pointer").or_else(|| v.get("xy"))?.as_array()?;
            Some((arr.first()?.as_f64()?, arr.get(1)?.as_f64()?))
        });

    match action.as_str() {
        "done" | "complete" | "finished" => DexterDecision::Done { confidence },
        "scroll_down" => DexterDecision::Scroll {
            direction: "down",
            amount: 3,
            confidence,
        },
        "scroll_up" => DexterDecision::Scroll {
            direction: "up",
            amount: 3,
            confidence,
        },
        "double_click" | "dblclick" => match xy {
            Some((x, y)) => DexterDecision::Click {
                x: to_norm_1000(x),
                y: to_norm_1000(y),
                button: "left",
                double_click: true,
                confidence,
            },
            None => DexterDecision::None,
        },
        "right_click" => match xy {
            Some((x, y)) => DexterDecision::Click {
                x: to_norm_1000(x),
                y: to_norm_1000(y),
                button: "right",
                double_click: false,
                confidence,
            },
            None => DexterDecision::None,
        },
        "click" | "left_click" | "move_click" | "" => match xy {
            Some((x, y)) => DexterDecision::Click {
                x: to_norm_1000(x),
                y: to_norm_1000(y),
                button: "left",
                double_click: false,
                confidence,
            },
            None => DexterDecision::None,
        },
        _ => DexterDecision::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_best_dexter_served_grid() {
        assert_eq!(pick_dexter_grid(1920, 1080), (960, 512));
        assert_eq!(pick_dexter_grid(1280, 800), (896, 544));
        assert_eq!(pick_dexter_grid(1024, 768), (800, 608));
    }

    #[test]
    fn parses_live_ninfer_rows_and_status_response() {
        let live = json!({
            "first_t": 0.066,
            "inference_ms": 650.0,
            "rows": [
                [0.25, 0.20, 0.0, 0.0, 0.0],
                [0.25, 0.20, 1.0, 0.0, 0.0],
                [0.25, 0.20, 0.0, 0.0, 0.0]
            ],
            "step_status": "none"
        });
        assert_eq!(
            parse_dexter_response(&live),
            DexterDecision::Click {
                x: 250,
                y: 200,
                button: "left",
                double_click: false,
                confidence: 0.9
            }
        );

        let dbl = json!({
            "rows": [
                [0.5, 0.5, 1.0, 0.0, 0.0],
                [0.5, 0.5, 0.0, 0.0, 0.0],
                [0.5, 0.5, 1.0, 0.0, 0.0]
            ],
            "step_status": "none"
        });
        assert_eq!(
            parse_dexter_response(&dbl),
            DexterDecision::Click {
                x: 500,
                y: 500,
                button: "left",
                double_click: true,
                confidence: 0.9
            }
        );

        let done = json!({"rows": [], "step_status": "done"});
        assert_eq!(
            parse_dexter_response(&done),
            DexterDecision::Done { confidence: 0.95 }
        );

        let no_click = json!({
            "rows": [
                [0.264, 0.208, 0.0, 0.0, 0.0],
                [0.264, 0.208, 0.0, 0.0, 0.0]
            ],
            "step_status": "none"
        });
        assert_eq!(
            parse_dexter_response(&no_click),
            DexterDecision::Move {
                x: 264,
                y: 208,
                confidence: 0.75
            }
        );
    }

    #[test]
    fn parses_dexter_norm_float_and_int_responses() {
        let f = json!({"action": "click", "x": 0.25, "y": 0.75, "confidence": 0.91});
        assert_eq!(
            parse_dexter_response(&f),
            DexterDecision::Click {
                x: 250,
                y: 750,
                button: "left",
                double_click: false,
                confidence: 0.91
            }
        );

        let p = json!({"gesture": "double_click", "pointer": [500, 300]});
        assert_eq!(
            parse_dexter_response(&p),
            DexterDecision::Click {
                x: 500,
                y: 300,
                button: "left",
                double_click: true,
                confidence: 1.0
            }
        );

        assert_eq!(
            parse_dexter_response(&json!({"action": "scroll_down"})),
            DexterDecision::Scroll {
                direction: "down",
                amount: 3,
                confidence: 1.0
            }
        );
        assert_eq!(
            parse_dexter_response(&json!({"action": "done", "confidence": 0.95})),
            DexterDecision::Done { confidence: 0.95 }
        );
    }
}
