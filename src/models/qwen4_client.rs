//! OpenAI-compatible client for local `Qwen4-35B-A3B` (Tier 1 fast + Tier 2 smart/recovery).

use crate::config::Qwen4Config;
use crate::models::prompts::qwen4_tools_schema;
use crate::types::{LLMUsage, RecoveryPlan, ToolCall};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Qwen4Client {
    http: reqwest::Client,
    cfg: Qwen4Config,
}

impl Qwen4Client {
    pub fn new(cfg: Qwen4Config) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs_f64(cfg.timeout_s.max(25.0)))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .tcp_nodelay(true)
            .build()
            .context("Failed to build reqwest client for Qwen4")?;
        Ok(Self { http, cfg })
    }

    pub fn config(&self) -> &Qwen4Config {
        &self.cfg
    }

    fn base(&self) -> &str {
        self.cfg.base_url.trim_end_matches('/')
    }

    pub async fn health(&self) -> bool {
        let url = format!("{}/models", self.base());
        match self
            .http
            .get(&url)
            .bearer_auth(&self.cfg.api_key)
            .send()
            .await
        {
            Ok(resp) => resp.status().is_success(),
            Err(_) => false,
        }
    }

    /// Fast conversational reply for greetings/questions (does NOT invoke desktop automation tools).
    /// When `screenshot_data_uri` is provided, sends a multimodal vision message so Qwen4 can read
    /// the actual screen (e.g. Discord chats, browsers, terminals).
    pub async fn chat_reply(
        &self,
        user_message: &str,
        screen_context: Option<&str>,
        screenshot_data_uri: Option<&str>,
    ) -> Result<(String, LLMUsage)> {
        let url = format!("{}/chat/completions", self.base());
        let text_prompt = match screen_context {
            Some(ctx) if !ctx.trim().is_empty() => {
                format!("USER QUESTION: {user_message}\n\nCURRENT ACTIVE WINDOW:\n{ctx}")
            }
            _ => user_message.to_string(),
        };
        let user_content: Value = match screenshot_data_uri {
            Some(uri) if self.cfg.supports_vision && !uri.is_empty() => json!([
                { "type": "text", "text": text_prompt },
                { "type": "image_url", "image_url": { "url": uri } }
            ]),
            _ => Value::String(text_prompt),
        };
        let body = json!({
            "model": self.cfg.model,
            "messages": [
                {
                    "role": "system",
                    "content": "You are Sky Crash, a concise voice assistant on Linux. Reply in ONE very short natural spoken sentence (maximum 12 words). No filler, no lists, no markdown, no XML, no meta-commentary."
                },
                {
                    "role": "user",
                    "content": user_content
                }
            ],
            "temperature": 0.3,
            "max_tokens": 64,
            "cache_prompt": true,
            "reasoning_effort": "none",
            "chat_template_kwargs": {
                "enable_thinking": false,
                "preserve_thinking": false
            }
        });

        let started = Instant::now();
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.api_key)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("Qwen4 chat_reply HTTP request failed ({url})"))?;
        if !resp.status().is_success() {
            let code = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Qwen4 chat_reply failed ({code}): {text}");
        }
        let v: Value = resp
            .json()
            .await
            .context("Qwen4 chat_reply invalid JSON")?;
        let usage = extract_usage(&v, started.elapsed().as_millis() as u64);
        let raw = v
            .pointer("/choices/0/message/content")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim();
        let cleaned = strip_think_tags(raw);
        let reply = if cleaned.is_empty() {
            "I'm here and ready.".to_string()
        } else {
            cleaned
        };
        Ok((reply, usage))
    }

    /// Tier 1: Fast generative single tool call (`reasoning_effort = low/none`, `preserve_thinking = false`).
    pub async fn fast_tool_call(&self, messages: &[Value]) -> Result<(ToolCall, LLMUsage)> {
        let url = format!("{}/chat/completions", self.base());
        let enable_thinking = self.cfg.fast_reasoning_effort != "none";
        let body = json!({
            "model": self.cfg.model,
            "messages": messages,
            "tools": qwen4_tools_schema(),
            "tool_choice": "required",
            "parallel_tool_calls": false,
            "temperature": self.cfg.fast_temperature,
            "top_p": 1.0,
            "max_tokens": self.cfg.fast_max_tokens.clamp(64, 256),
            "cache_prompt": true,
            "reasoning_effort": self.cfg.fast_reasoning_effort,
            "chat_template_kwargs": {
                "enable_thinking": enable_thinking,
                "preserve_thinking": self.cfg.preserve_thinking && enable_thinking
            }
        });

        let started = Instant::now();
        let resp = match self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.api_key)
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(first_err) => {
                // Fast retry with thinking disabled on timeout/connection reset
                let fallback_body = json!({
                    "model": self.cfg.model,
                    "messages": messages,
                    "tools": qwen4_tools_schema(),
                    "tool_choice": "required",
                    "parallel_tool_calls": false,
                    "temperature": 0.0,
                    "max_tokens": self.cfg.fast_max_tokens.min(180),
                    "cache_prompt": true,
                    "reasoning_effort": "none",
                    "chat_template_kwargs": {
                        "enable_thinking": false,
                        "preserve_thinking": false
                    }
                });
                self.http
                    .post(&url)
                    .bearer_auth(&self.cfg.api_key)
                    .json(&fallback_body)
                    .send()
                    .await
                    .with_context(|| {
                        format!("Qwen4 fast_tool_call HTTP request failed ({url}): {first_err}")
                    })?
            }
        };
        if !resp.status().is_success() {
            let code = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Qwen4 fast_tool_call failed ({code}): {text}");
        }
        let v: Value = resp
            .json()
            .await
            .context("Qwen4 fast_tool_call invalid JSON")?;
        let usage = extract_usage(&v, started.elapsed().as_millis() as u64);
        tracing::info!(
            "Qwen4 fast_tool_call: {}ms | effort={} thinking={} max={} | prompt={} cached={} out={}",
            usage.latency_ms,
            self.cfg.fast_reasoning_effort,
            enable_thinking,
            self.cfg.fast_max_tokens.clamp(64, 256),
            usage.prompt_tokens,
            usage.cached_tokens,
            usage.completion_tokens
        );

        let msg = v
            .pointer("/choices/0/message")
            .context("Qwen4 response missing choices[0].message")?;
        if let Some(tc) = msg.pointer("/tool_calls/0/function") {
            let name = tc
                .get("name")
                .and_then(|s| s.as_str())
                .context("tool_call missing function.name")?
                .to_string();
            let args_val = match tc.get("arguments") {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                }
                Some(other) => other.clone(),
                None => json!({}),
            };
            return Ok((
                ToolCall {
                    tool: name,
                    args: args_val,
                },
                usage,
            ));
        }

        // Fallback: parse JSON tool call from message content if parser emitted inline JSON
        if let Some(content) = msg.get("content").and_then(|s| s.as_str()) {
            let cleaned = strip_json_fences(content);
            if let Ok(tc) = serde_json::from_str::<ToolCall>(&cleaned) {
                return Ok((tc, usage));
            }
        }

        bail!("Qwen4 fast_tool_call returned neither tool_calls nor parseable ToolCall JSON")
    }

    /// Tier 2: Slow smart planning / visual grounding / stuck recovery (`reasoning_effort = high/xhigh`).
    pub async fn smart_plan_or_recover(
        &self,
        messages: &[Value],
        hard_recovery: bool,
    ) -> Result<(RecoveryPlan, LLMUsage)> {
        let url = format!("{}/chat/completions", self.base());
        let effort = if hard_recovery {
            &self.cfg.hard_recovery_effort
        } else {
            &self.cfg.smart_reasoning_effort
        };
        let max_tokens = if hard_recovery {
            self.cfg.hard_recovery_max_tokens.clamp(192, 1024)
        } else {
            self.cfg.smart_max_tokens.clamp(128, 512)
        };
        let enable_thinking = effort != "none";

        let body = json!({
            "model": self.cfg.model,
            "messages": messages,
            "temperature": self.cfg.smart_temperature,
            "top_p": 0.9,
            "max_tokens": max_tokens,
            "cache_prompt": true,
            "reasoning_effort": effort,
            "chat_template_kwargs": {
                "enable_thinking": enable_thinking,
                "preserve_thinking": self.cfg.preserve_thinking && enable_thinking
            }
        });

        let started = Instant::now();
        let resp = match self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.api_key)
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(first_err) => {
                // Auto-recover from timeout/reset by retrying immediately in fast non-thinking mode
                let fast_fallback = json!({
                    "model": self.cfg.model,
                    "messages": messages,
                    "temperature": 0.0,
                    "top_p": 0.9,
                    "max_tokens": 384,
                    "cache_prompt": true,
                    "reasoning_effort": "none",
                    "chat_template_kwargs": {
                        "enable_thinking": false,
                        "preserve_thinking": false
                    }
                });
                self.http
                    .post(&url)
                    .bearer_auth(&self.cfg.api_key)
                    .json(&fast_fallback)
                    .send()
                    .await
                    .with_context(|| {
                        format!(
                            "Qwen4 smart_plan_or_recover HTTP request failed ({url}): {first_err}"
                        )
                    })?
            }
        };
        if !resp.status().is_success() {
            let code = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Qwen4 smart_plan_or_recover failed ({code}): {text}");
        }
        let v: Value = resp
            .json()
            .await
            .context("Qwen4 smart_plan_or_recover invalid JSON")?;
        let usage = extract_usage(&v, started.elapsed().as_millis() as u64);
        tracing::info!(
            "Qwen4 smart_plan_or_recover: {}ms | hard={} effort={} thinking={} max={} | prompt={} cached={} out={}",
            usage.latency_ms,
            hard_recovery,
            effort,
            enable_thinking,
            max_tokens,
            usage.prompt_tokens,
            usage.cached_tokens,
            usage.completion_tokens
        );

        let content = v
            .pointer("/choices/0/message/content")
            .and_then(|s| s.as_str())
            .context("Qwen4 smart response missing choices[0].message.content")?;
        let cleaned = strip_json_fences(content);
        let plan: RecoveryPlan = serde_json::from_str(&cleaned)
            .or_else(|_| serde_json::from_str(&repair_truncated_json(&cleaned)))
            .with_context(|| format!("Failed to deserialize RecoveryPlan from: {cleaned}"))?;

        Ok((plan, usage))
    }
}

/// Balance any missing closing `]` / `}` on truncated JSON responses from reasoning models.
fn repair_truncated_json(raw: &str) -> String {
    let s = raw.trim().trim_end_matches(',');
    let mut stack: Vec<char> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                if stack.last() == Some(&ch) {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    let mut repaired = s.to_string();
    if in_str {
        repaired.push('"');
    }
    while let Some(close) = stack.pop() {
        repaired.push(close);
    }
    repaired
}

fn extract_usage(v: &Value, latency_ms: u64) -> LLMUsage {
    let prompt_tokens = v
        .pointer("/usage/prompt_tokens")
        .and_then(|n| n.as_u64())
        .unwrap_or(0);
    let completion_tokens = v
        .pointer("/usage/completion_tokens")
        .and_then(|n| n.as_u64())
        .unwrap_or(0);
    let cached_tokens = v
        .pointer("/usage/prompt_tokens_details/cached_tokens")
        .and_then(|n| n.as_u64())
        .unwrap_or(0);
    LLMUsage {
        prompt_tokens,
        cached_tokens,
        completion_tokens,
        latency_ms,
    }
}

pub fn strip_json_fences(raw: &str) -> String {
    let no_think = strip_think_tags(raw);
    let trimmed = no_think.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        if let Some(end) = rest.rfind("```") {
            return rest[..end].trim().to_string();
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end > start {
            return trimmed[start..=end].to_string();
        }
    }
    trimmed.to_string()
}

fn strip_think_tags(raw: &str) -> String {
    let mut s = raw.to_string();
    while let Some(start) = s.find("<think>") {
        if let Some(end_rel) = s[start..].find("</think>") {
            let end = start + end_rel + "</think>".len();
            s.replace_range(start..end, "");
        } else {
            s.truncate(start);
            break;
        }
    }
    s.trim().to_string()
}

/// Check if an input is obviously conversational chat vs a desktop automation command.
pub fn looks_like_chat_heuristically(text: &str) -> Option<bool> {
    let lower = text.trim().to_lowercase();
    let cleaned: String = lower
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect();
    let norm = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm.is_empty() {
        return Some(true);
    }

    // Explicit desktop automation verbs -> definitely desktop action
    let action_verbs = [
        "open ", "launch ", "start ", "close ", "click ", "press ", "type ", "write ",
        "scroll ", "switch ", "focus ", "navigate ", "go to ", "search ", "find ",
        "enable ", "disable ", "toggle ", "turn on ", "turn off ", "minimize ",
        "maximize ", "move ", "resize ", "copy ", "paste ", "delete ", "save ",
        "play ", "pause ", "mute ", "unmute ", "volume ", "screenshot",
    ];
    for v in action_verbs {
        if norm.starts_with(v) || norm.contains(&format!(" {v}")) {
            return Some(false);
        }
    }

    // Pure greetings / small talk / mic tests / screen questions -> definitely chat
    let greetings = [
        "hello", "hi", "hey", "yo", "sup", "hola", "good morning", "good afternoon",
        "good evening", "how are you", "whats up", "what s up", "can you hear me",
        "do you hear me", "testing", "test", "hello there", "hi there", "hey there",
        "thank you", "thanks", "who are you", "what are you", "what can you do",
        "are you there", "are you working", "what is on my screen", "whats on my screen",
        "what s on my screen", "what do you see", "describe my screen", "describe the screen",
        "what", "huh", "why", "wait what", "sorry", "excuse me", "repeat",
        "say that again", "what did you say", "what happened", "explain", "pardon",
    ];
    if greetings.iter().any(|g| norm == *g || norm.starts_with(&format!("{g} "))) {
        return Some(true);
    }
    None
}

pub fn asks_about_screen(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("screen")
        || lower.contains("window")
        || lower.contains("what do you see")
        || lower.contains("looking at")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RecoveryStrategy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_qwen4() -> (String, tokio::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(req.clone()).await;

                let body = if req.contains("\"tool_choice\":\"required\"") {
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "type_text",
                                        "arguments": "{\"text\":\"hello\",\"press_enter\":true}"
                                    }
                                }]
                            }
                        }],
                        "usage": {
                            "prompt_tokens": 1800,
                            "completion_tokens": 32,
                            "prompt_tokens_details": {"cached_tokens": 820}
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "```json\n{\"diagnosis\":\"Need search\",\"strategy\":\"DELEGATE_S1\",\"override_action\":null,\"subgoals\":[{\"id\":\"sg1\",\"description\":\"Click Search\",\"target_app\":\"firefox\",\"done_when\":\"Search focused\",\"max_s1_steps\":6,\"status\":\"pending\"}],\"hints_for_s1\":\"Click id 1\"}\n```"
                            }
                        }],
                        "usage": {
                            "prompt_tokens": 2200,
                            "completion_tokens": 90,
                            "prompt_tokens_details": {"cached_tokens": 900}
                        }
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}/v1"), rx)
    }

    #[tokio::test]
    async fn fast_tool_call_and_smart_recovery_payloads() {
        let (base_url, mut rx) = spawn_mock_qwen4().await;
        let cfg = Qwen4Config {
            base_url,
            ..Default::default()
        };
        let client = Qwen4Client::new(cfg).unwrap();

        let (tc, usage) = client
            .fast_tool_call(&[json!({"role": "user", "content": "type hello"})])
            .await
            .unwrap();
        assert_eq!(tc.tool, "type_text");
        assert_eq!(usage.cached_tokens, 820);
        let req1 = rx.recv().await.unwrap();
        assert!(req1.contains("\"reasoning_effort\":\"none\""));
        assert!(req1.contains("\"enable_thinking\":false"));
        assert!(req1.contains("\"cache_prompt\":true"));
        assert!(req1.contains("\"preserve_thinking\":false"));

        let (plan, usage2) = client
            .smart_plan_or_recover(&[json!({"role": "user", "content": "recover"})], true)
            .await
            .unwrap();
        assert_eq!(plan.strategy, RecoveryStrategy::DelegateS1);
        assert_eq!(plan.subgoals.len(), 1);
        assert_eq!(usage2.cached_tokens, 900);
        let req2 = rx.recv().await.unwrap();
        assert!(req2.contains("\"reasoning_effort\":\"low\""));
        assert!(req2.contains("\"cache_prompt\":true"));
    }
}
