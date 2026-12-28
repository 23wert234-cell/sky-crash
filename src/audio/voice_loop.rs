//! Hands-free VoiceController combining Cohere ASR (:8010), Pokka TTS (:8020), and d1-omni (:8030).

use crate::audio::asr::{record_utterance_wav, record_utterance_wav_with_hooks, CohereASRClient};
use crate::audio::tts::PokkaTTSClient;
use crate::config::{AsrConfig, TtsConfig};
use crate::models::d1_client::D1OmniClient;
use crate::safety::confirm::VoiceConfirmHook;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct VoiceController {
    asr: CohereASRClient,
    tts: PokkaTTSClient,
    d1: D1OmniClient,
    asr_cfg: AsrConfig,
    tts_cfg: TtsConfig,
}

impl VoiceController {
    pub fn new(
        asr: CohereASRClient,
        tts: PokkaTTSClient,
        d1: D1OmniClient,
        asr_cfg: AsrConfig,
        tts_cfg: TtsConfig,
    ) -> Self {
        Self {
            asr,
            tts,
            d1,
            asr_cfg,
            tts_cfg,
        }
    }

    pub async fn speak_status(&self, text: &str) {
        if !self.tts_cfg.enabled {
            return;
        }
        if let Err(err) = self.tts.speak(text, None).await {
            warn!("Pokka TTS playback warning: {err:#}");
        }
    }

    /// Listen via PipeWire, triage emergency stop with d1-omni, then transcribe goal via Cohere ASR.
    pub async fn listen_for_goal(&self) -> Result<Option<String>> {
        self.listen_for_goal_with_hooks(None, None).await
    }

    /// Listen with optional manual stop flag and live RMS level callback `(rms, speech_detected)`.
    pub async fn listen_for_goal_with_hooks(
        &self,
        stop_signal: Option<Arc<AtomicBool>>,
        on_level: Option<Box<dyn FnMut(f64, bool) + Send>>,
    ) -> Result<Option<String>> {
        let wav =
            record_utterance_wav_with_hooks(&self.asr_cfg, None, stop_signal, on_level).await?;
        if wav.len() <= 44 {
            return Ok(None);
        }
        // Run d1-omni stop triage AND Cohere ASR transcription IN PARALLEL for much lower latency!
        let (triage_res, asr_res) = tokio::join!(
            self.d1.triage_voice_command(&wav),
            self.asr.transcribe_wav(&wav, "goal.wav"),
        );
        if let Ok(triage) = triage_res {
            let is_stop = triage
                .answers
                .get("is_stop")
                .and_then(|a| a.noul)
                .unwrap_or(0.0);
            if is_stop >= 0.85 {
                self.speak_status("Stopping.").await;
                return Ok(None);
            }
        }
        let text = asr_res?;
        if text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text))
        }
    }

    /// Pokka speaks confirmation prompt -> record <=4s reply -> d1-omni evaluates audio directly.
    pub async fn confirm_high_risk_voice(&self, action_summary: &str) -> Result<(bool, bool)> {
        let prompt = format!(
            "Confirm high risk action: {action_summary}. Say yes to proceed, or stop to cancel."
        );
        self.speak_status(&prompt).await;
        let wav = record_utterance_wav(&self.asr_cfg, Some(4.0)).await?;
        if wav.len() <= 44 {
            return Ok((false, false));
        }
        let (confirmed, abort_run, _prob) = self
            .d1
            .triage_voice_confirmation(&wav, action_summary)
            .await?;
        Ok((confirmed, abort_run))
    }
}

#[async_trait]
impl VoiceConfirmHook for VoiceController {
    async fn confirm_voice(&self, action_summary: &str) -> Result<(bool, bool)> {
        self.confirm_high_risk_voice(action_summary).await
    }
}
