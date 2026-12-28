//! User confirmation gate supporting CLI, `kdialog`, `zenity`, and Pokka + `d1-omni` voice confirmation.

use crate::config::SecurityConfig;
use crate::types::RiskLevel;
use anyhow::Result;
use async_trait::async_trait;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

#[async_trait]
pub trait VoiceConfirmHook: Send + Sync {
    async fn confirm_voice(&self, action_summary: &str) -> Result<(bool, bool)>;
}

#[derive(Clone)]
pub struct ConfirmationGate {
    cfg: SecurityConfig,
    voice_hook: Option<Arc<dyn VoiceConfirmHook>>,
}

impl ConfirmationGate {
    pub fn new(cfg: SecurityConfig, voice_hook: Option<Arc<dyn VoiceConfirmHook>>) -> Self {
        Self { cfg, voice_hook }
    }

    pub fn needs_confirmation(&self, risk: RiskLevel) -> bool {
        match self.cfg.policy.as_str() {
            "auto" => false,
            "confirm_all" => true,
            _ => matches!(risk, RiskLevel::High),
        }
    }

    /// Returns `(approved, abort_run)`.
    pub async fn confirm(&self, risk: RiskLevel, action_summary: &str, reason: &str) -> Result<(bool, bool)> {
        if risk == RiskLevel::Blocked {
            return Ok((false, false));
        }
        if !self.needs_confirmation(risk) {
            return Ok((true, false));
        }

        if self.cfg.confirm_backend == "voice" {
            if let Some(ref hook) = self.voice_hook {
                return hook.confirm_voice(action_summary).await;
            }
        }

        if self.cfg.confirm_backend == "kdialog" {
            let msg = format!("Sky Crash confirmation ({risk:?}):\n{action_summary}\nReason: {reason}");
            let status = tokio::time::timeout(
                Duration::from_secs(self.cfg.confirm_timeout_s),
                Command::new("kdialog").args(["--yesno", &msg]).status(),
            )
            .await;
            return Ok((matches!(status, Ok(Ok(s)) if s.success()), false));
        }

        if self.cfg.confirm_backend == "zenity" {
            let msg = format!("Sky Crash confirmation ({risk:?}): {action_summary} ({reason})");
            let status = tokio::time::timeout(
                Duration::from_secs(self.cfg.confirm_timeout_s),
                Command::new("zenity")
                    .args(["--question", "--text", &msg])
                    .status(),
            )
            .await;
            return Ok((matches!(status, Ok(Ok(s)) if s.success()), false));
        }

        // Default: CLI prompt
        let summary = action_summary.to_string();
        let reason_owned = reason.to_string();
        let res = tokio::task::spawn_blocking(move || {
            print!("[CONFIRM {risk:?}] {summary} ({reason_owned}) [y/N/stop]: ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            let ans = line.trim().to_lowercase();
            if ans == "stop" || ans == "abort" {
                (false, true)
            } else {
                (ans == "y" || ans == "yes", false)
            }
        })
        .await?;
        Ok(res)
    }
}
