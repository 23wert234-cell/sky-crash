//! Liquid AI `d1-omni-600M` System One decision client (`POST /v1/systemone`).

use crate::config::D1OmniConfig;
use crate::types::{D1Answer, D1Response, Subgoal};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub struct D1OmniClient {
    http: reqwest::Client,
    cfg: D1OmniConfig,
    media_field: Arc<RwLock<String>>,
}

#[derive(Debug, Deserialize)]
struct RawD1Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct RawD1Response {
    #[serde(default)]
    model: String,
    #[serde(default)]
    answers: HashMap<String, D1Answer>,
    usage: Option<RawD1Usage>,
}

impl D1OmniClient {
    pub fn new(cfg: D1OmniConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs_f64(cfg.timeout_s.max(0.5)))
            .tcp_nodelay(true)
            .build()
            .context("Failed to build reqwest client for d1-omni")?;
        let media_field = Arc::new(RwLock::new(cfg.media_field.clone()));
        Ok(Self {
            http,
            cfg,
            media_field,
        })
    }

    pub fn config(&self) -> &D1OmniConfig {
        &self.cfg
    }

    fn base(&self) -> &str {
        self.cfg.base_url.trim_end_matches('/')
    }

    pub async fn health(&self) -> bool {
        let url = format!("{}/health", self.base());
        match self.http.get(&url).send().await {
            Ok(resp) => resp.status().is_success(),
            Err(_) => false,
        }
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = format!("{}/v1/models", self.base());
        let v: Value = self
            .http
            .get(&url)
            .send()
            .await
            .context("d1-omni /v1/models request failed")?
            .error_for_status()
            .context("d1-omni /v1/models non-2xx")?
            .json()
            .await
            .context("d1-omni /v1/models invalid JSON")?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(|s| s.as_str()) {
                    out.push(id.to_string());
                }
            }
        }
        Ok(out)
    }

    pub async fn decide(
        &self,
        state: Option<Value>,
        questions: Value,
        media_data_uris: Option<&[String]>,
    ) -> Result<D1Response> {
        let url = format!("{}/v1/systemone", self.base());
        let active_field = self.media_field.read().await.clone();

        let started = Instant::now();
        let resp = self
            .send_systemone(&url, &state, &questions, media_data_uris, &active_field)
            .await?;

        let status = resp.status();
        let final_resp = if (status.as_u16() == 400 || status.as_u16() == 422)
            && media_data_uris.is_some_and(|m| !m.is_empty())
        {
            let alt_field = if active_field == "files" {
                "images"
            } else {
                "files"
            };
            let retry = self
                .send_systemone(&url, &state, &questions, media_data_uris, alt_field)
                .await?;
            if retry.status().is_success() {
                *self.media_field.write().await = alt_field.to_string();
            }
            retry
        } else {
            resp
        };

        if !final_resp.status().is_success() {
            let code = final_resp.status();
            let body = final_resp.text().await.unwrap_or_default();
            bail!("d1-omni /v1/systemone failed ({code}): {body}");
        }

        let raw: RawD1Response = final_resp
            .json()
            .await
            .context("Failed to parse d1-omni /v1/systemone JSON response")?;

        let latency_ms = started.elapsed().as_millis() as u64;
        let (input_tokens, output_tokens) = raw
            .usage
            .map(|u| (u.input_tokens, u.output_tokens))
            .unwrap_or((0, 0));

        Ok(D1Response {
            model: if raw.model.is_empty() {
                self.cfg.model.clone()
            } else {
                raw.model
            },
            answers: raw.answers,
            input_tokens,
            output_tokens,
            latency_ms,
        })
    }

    async fn send_systemone(
        &self,
        url: &str,
        state: &Option<Value>,
        questions: &Value,
        media_data_uris: Option<&[String]>,
        media_field: &str,
    ) -> Result<reqwest::Response> {
        let mut payload = serde_json::Map::new();
        payload.insert("model".to_string(), Value::String(self.cfg.model.clone()));
        payload.insert(
            "state".to_string(),
            state.clone().unwrap_or(Value::Null),
        );
        payload.insert("questions".to_string(), questions.clone());
        if let Some(uris) = media_data_uris {
            if !uris.is_empty() {
                payload.insert(media_field.to_string(), json!(uris));
            }
        }
        self.http
            .post(url)
            .json(&Value::Object(payload))
            .send()
            .await
            .context("d1-omni HTTP request failed")
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn evaluate_ui_step(
        &self,
        goal: &str,
        subgoal: Option<&Subgoal>,
        hints: &str,
        recent_actions: &[String],
        ui_dsl: &str,
        candidate_map: &BTreeMap<String, String>,
        screenshot_uri: Option<&str>,
    ) -> Result<D1Response> {
        let subgoal_line = match subgoal {
            Some(sg) => format!("{} (done_when: {})", sg.description, sg.done_when),
            None => goal.to_string(),
        };
        let recent_block = if recent_actions.is_empty() {
            "none".to_string()
        } else {
            recent_actions.join("\n")
        };
        let state_str = format!(
            "GOAL: {goal}\nACTIVE_SUBGOAL: {subgoal_line}\nHINTS: {}\nRECENT:\n{recent_block}\nUI:\n{ui_dsl}",
            if hints.is_empty() { "none" } else { hints }
        );

        let mut criteria = serde_json::Map::new();
        for (k, v) in candidate_map {
            criteria.insert(k.clone(), Value::String(v.clone()));
        }
        if !criteria.contains_key("NONE") {
            criteria.insert(
                "NONE".to_string(),
                Value::String("None of the listed candidates match".to_string()),
            );
        }

        let questions = json!({
            "subgoal_done": {
                "type": "noul",
                "instructions": "Is the ACTIVE_SUBGOAL done_when condition already visibly satisfied in UI?",
                "criteria": {
                    "true": "The done_when condition is visibly satisfied.",
                    "false": "More actions are still needed."
                }
            },
            "next_mode": {
                "type": "choice",
                "instructions": "What is the single best next step?",
                "criteria": {
                    "click_candidate": "Click one of the candidate UI elements listed in target_element (including OCR text buttons/tabs/links).",
                    "scroll_down": "Scroll down the active page/pane to reveal the target button or content.",
                    "scroll_up": "Scroll up the active page/pane to reveal the target button or content.",
                    "press_enter": "Press Enter to submit a focused form, search box, URL bar, or chat message.",
                    "next_tab": "Switch to the next browser tab (Ctrl+Tab) to find the requested site/page.",
                    "need_generation": "Must type specific text, use a special shortcut, or launch/focus an app.",
                    "need_vision": "Required target is missing from UI text (canvas/image/custom widget).",
                    "escalate_s2": "Ambiguous, stuck, or requires multi-step reasoning from Qwen 4.",
                    "done": "The overall GOAL is completely finished."
                }
            },
            "target_element": {
                "type": "choice",
                "instructions": "If clicking, which candidate element should be clicked?",
                "criteria": Value::Object(criteria)
            },
            "is_destructive": {
                "type": "noul",
                "instructions": "Would executing this step delete data, send a message/payment, or change critical system settings?",
                "criteria": {
                    "true": "Potentially destructive, financial, external send, or irreversible.",
                    "false": "Safe read-only navigation or reversible UI toggle."
                }
            }
        });

        let media: Option<Vec<String>> = screenshot_uri.map(|u| vec![u.to_string()]);
        self.decide(
            Some(Value::String(state_str)),
            questions,
            media.as_deref(),
        )
        .await
    }

    pub async fn triage_voice_confirmation(
        &self,
        wav_bytes: &[u8],
        action_summary: &str,
    ) -> Result<(bool, bool, f64)> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
        let uri = format!("data:audio/wav;base64,{b64}");
        let state = format!(
            "User was asked to confirm a high-risk desktop action: {action_summary}. Evaluate the user's spoken reply."
        );
        let questions = json!({
            "confirmed": {
                "type": "noul",
                "instructions": "Did the speaker clearly say yes / confirm / proceed?",
                "criteria": {
                    "true": "Speaker clearly approves proceeding.",
                    "false": "Speaker declined, hesitated, said stop, or did not confirm."
                }
            },
            "abort_run": {
                "type": "noul",
                "instructions": "Did the speaker say stop, cancel, or abort the automation?",
                "criteria": {
                    "true": "Speaker wants to stop or cancel the run.",
                    "false": "Speaker did not ask to abort."
                }
            }
        });
        let resp = self
            .decide(Some(Value::String(state)), questions, Some(&[uri]))
            .await?;
        let confirm_prob = resp
            .answers
            .get("confirmed")
            .and_then(|a| a.noul)
            .unwrap_or(0.0);
        let abort_prob = resp
            .answers
            .get("abort_run")
            .and_then(|a| a.noul)
            .unwrap_or(0.0);
        let abort_run = abort_prob >= 0.50;
        let confirmed = confirm_prob >= self.cfg.voice_confirm_threshold && abort_prob < 0.20;
        Ok((confirmed, abort_run, confirm_prob))
    }

    pub async fn triage_voice_command(&self, wav_bytes: &[u8]) -> Result<D1Response> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
        let uri = format!("data:audio/wav;base64,{b64}");
        let questions = json!({
            "is_stop": {
                "type": "noul",
                "instructions": "Is the speaker asking to immediately stop or halt automation?",
                "criteria": {
                    "true": "Speaker says stop, halt, abort, or cancel now.",
                    "false": "Speaker is giving a task or normal query."
                }
            },
            "intent": {
                "type": "choice",
                "instructions": "Classify the spoken utterance intent.",
                "criteria": {
                    "desktop_task": "A desktop automation command or goal to execute.",
                    "stop": "Emergency stop or halt current automation.",
                    "cancel": "Cancel the current prompt or step.",
                    "status": "Asking for status or repeating last output."
                }
            }
        });
        self.decide(
            Some(Value::String("Spoken voice command from user.".to_string())),
            questions,
            Some(&[uri]),
        )
        .await
    }

    /// Classify whether a user utterance is casual conversation (`true`) or a desktop UI action (`false`).
    pub async fn classify_is_chat(&self, text: &str) -> Result<bool> {
        let questions = json!({
            "route": {
                "type": "choice",
                "instructions": "Is the user just chatting/asking a question, or asking to control/automate apps on their desktop?",
                "criteria": {
                    "chat": "Greeting, small talk, question, joke, or general conversation requiring only a spoken/text reply.",
                    "desktop_action": "Command to click, type, open/close apps, change settings, browse, or interact with the desktop UI."
                }
            }
        });
        let resp = self
            .decide(Some(Value::String(format!("USER: {text}"))), questions, None)
            .await?;
        if let Some(ans) = resp.answers.get("route") {
            let is_chat = ans.choice.as_deref() == Some("chat");
            let prob = ans
                .probabilities
                .get("chat")
                .copied()
                .unwrap_or(if is_chat { 0.8 } else { 0.0 });
            return Ok(is_chat && prob >= 0.65);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_d1(reject_files_once: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut rejected = false;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();

                let (status, body) = if req.starts_with("GET /health") {
                    ("200 OK", r#"{"status":"ok"}"#.to_string())
                } else if reject_files_once && !rejected && req.contains("\"files\"") {
                    rejected = true;
                    ("422 Unprocessable Entity", r#"{"error":"use images"}"#.to_string())
                } else {
                    (
                        "200 OK",
                        json!({
                            "model": "d1-omni-600m",
                            "answers": {
                                "subgoal_done": {"type": "noul", "noul": 0.05},
                                "next_mode": {
                                    "type": "choice",
                                    "choice": "click_candidate",
                                    "probabilities": {"click_candidate": 0.91, "escalate_s2": 0.09}
                                },
                                "target_element": {
                                    "type": "choice",
                                    "choice": "id_5",
                                    "probabilities": {"id_5": 0.94, "NONE": 0.06}
                                },
                                "is_destructive": {"type": "noul", "noul": 0.02}
                            },
                            "usage": {"input_tokens": 120, "output_tokens": 0}
                        })
                        .to_string(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn evaluates_ui_step_and_falls_back_media_field() {
        let base_url = spawn_mock_d1(true).await;
        let cfg = D1OmniConfig {
            base_url,
            media_field: "files".to_string(),
            ..Default::default()
        };
        let client = D1OmniClient::new(cfg).unwrap();
        assert!(client.health().await);

        let mut cands = BTreeMap::new();
        cands.insert("id_5".to_string(), "tab: Settings".to_string());

        let resp = client
            .evaluate_ui_step(
                "Open Settings",
                None,
                "",
                &[],
                "5|tab|\"Settings\"|@680,178",
                &cands,
                Some("data:image/jpeg;base64,AA=="),
            )
            .await
            .unwrap();

        assert_eq!(resp.output_tokens, 0);
        assert_eq!(
            resp.answers.get("target_element").unwrap().choice.as_deref(),
            Some("id_5")
        );
        assert_eq!(*client.media_field.read().await, "images");
    }
}
