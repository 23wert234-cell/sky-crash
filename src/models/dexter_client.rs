//! HTTP client for `SteelmanLabs/Dexter-1-0.8B` (Vision-Language-Action GUI motor model).
//!
//! Given a short instruction (e.g. `"Click Compose"`) and a single screenshot frame, Dexter
//! predicts direct normalized `[0..1000]` pointer coordinates and gestures (`click`, `double_click`,
//! `right_click`, `scroll`, `done`) without needing AT-SPI2 or Tesseract OCR.

use crate::config::DexterConfig;
use crate::perception::vision::backproject_normalized_xy;
use crate::types::{ToolCall, VisionFrame};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum DexterDecision {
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
}

impl DexterClient {
    pub fn new(cfg: DexterConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(400))
            .timeout(Duration::from_secs_f64(cfg.timeout_s.max(1.5)))
            .tcp_nodelay(true)
            .build()
            .context("Failed to build reqwest client for Dexter")?;
        let session_id = format!("skycrash-{}", uuid::Uuid::new_v4());
        Ok(Self {
            http,
            cfg,
            session_id,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn config(&self) -> &DexterConfig {
        &self.cfg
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

    /// Ask Dexter-1-0.8B for the next low-level mouse action on `frame`.
    pub async fn predict_action(
        &self,
        instruction: &str,
        frame: &VisionFrame,
    ) -> Result<(DexterDecision, u64)> {
        let url = format!("{}/v1/step", self.base());
        let body = json!({
            "session_id": self.session_id,
            "model": self.cfg.model,
            "instruction": instruction,
            "image": frame.data_uri,
            "coord_space": "norm_1000"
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
        Ok((parse_dexter_response(&v), latency_ms))
    }

    /// Convert a `DexterDecision` into a Sky Crash `ToolCall` in desktop-global coordinates.
    pub fn to_tool_call(&self, dec: &DexterDecision, frame: &VisionFrame) -> Option<ToolCall> {
        match dec {
            DexterDecision::Click {
                x,
                y,
                button,
                double_click,
                confidence,
            } if *confidence >= self.cfg.min_confidence => {
                let (gx, gy) = backproject_normalized_xy(*x, *y, frame);
                Some(ToolCall {
                    tool: "click".to_string(),
                    args: json!({
                        "x": gx,
                        "y": gy,
                        "button": button,
                        "double_click": double_click
                    }),
                })
            }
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

/// Normalize coordinates from either `[0..1]` floats or `[0..1000]` ints into `[0..1000]`.
fn to_norm_1000(val: f64) -> i32 {
    if (0.0..=1.0).contains(&val) {
        (val * 1000.0).round().clamp(0.0, 1000.0) as i32
    } else {
        val.round().clamp(0.0, 1000.0) as i32
    }
}

/// Parse common Dexter server JSON shapes into a typed `DexterDecision`.
pub fn parse_dexter_response(v: &Value) -> DexterDecision {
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
