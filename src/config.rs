//! TOML + environment configuration loader for Sky Crash.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub compositor: String,
    pub max_total_steps: usize,
    pub trace_dir: String,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            compositor: "auto".to_string(),
            max_total_steps: 40,
            trace_dir: "~/.local/state/sky-crash/runs".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct D1OmniConfig {
    pub base_url: String,
    pub model: String,
    pub media_field: String,
    pub timeout_s: f64,
    pub max_candidates: usize,
    pub subgoal_done_threshold: f64,
    pub click_mode_threshold: f64,
    pub click_target_threshold: f64,
    pub destructive_threshold: f64,
    pub voice_confirm_threshold: f64,
}

impl Default for D1OmniConfig {
    fn default() -> Self {
        Self {
            base_url: "http://192.168.4.137:8030".to_string(),
            model: "d1-omni-600m".to_string(),
            media_field: "files".to_string(),
            timeout_s: 3.0,
            max_candidates: 19,
            subgoal_done_threshold: 0.85,
            click_mode_threshold: 0.72,
            click_target_threshold: 0.78,
            destructive_threshold: 0.65,
            voice_confirm_threshold: 0.85,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Qwen4Config {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub fast_reasoning_effort: String,
    pub smart_reasoning_effort: String,
    pub hard_recovery_effort: String,
    pub preserve_thinking: bool,
    pub fast_temperature: f64,
    pub smart_temperature: f64,
    pub fast_max_tokens: u32,
    pub smart_max_tokens: u32,
    pub hard_recovery_max_tokens: u32,
    pub timeout_s: f64,
    pub supports_vision: bool,
}

impl Default for Qwen4Config {
    fn default() -> Self {
        Self {
            base_url: "http://192.168.4.148:8080/v1".to_string(),
            api_key: "local-qwen4".to_string(),
            model: "qwen4-35b-a3b-strata".to_string(),
            fast_reasoning_effort: "none".to_string(),
            smart_reasoning_effort: "none".to_string(),
            hard_recovery_effort: "low".to_string(),
            preserve_thinking: false,
            fast_temperature: 0.0,
            smart_temperature: 0.1,
            fast_max_tokens: 160,
            smart_max_tokens: 512,
            hard_recovery_max_tokens: 1024,
            timeout_s: 25.0,
            supports_vision: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FastModelConfig {
    /// Optional ultra-fast small LLM (e.g. Qwen3-1.7B, Qwen2.5-3B-Instruct, Hammer2.1-1.5B)
    /// used for instant conversational replies and Tier 1 fast tool calls before falling back to Qwen4.
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f64,
    pub max_tokens: u32,
    pub timeout_s: f64,
}

impl Default for FastModelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://192.168.4.157:8081/v1".to_string(),
            api_key: "local-fast".to_string(),
            model: "lfm3-omni-2b".to_string(),
            temperature: 0.0,
            max_tokens: 160,
            timeout_s: 8.0,
        }
    }
}

impl FastModelConfig {
    /// Convert into a `Qwen4Config` configured for pure non-thinking ultra-fast tool calls/chat.
    pub fn as_qwen_compat_config(&self) -> Qwen4Config {
        Qwen4Config {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            fast_reasoning_effort: "none".to_string(),
            smart_reasoning_effort: "none".to_string(),
            hard_recovery_effort: "none".to_string(),
            preserve_thinking: false,
            fast_temperature: self.temperature,
            smart_temperature: self.temperature,
            fast_max_tokens: self.max_tokens,
            smart_max_tokens: self.max_tokens.max(512),
            hard_recovery_max_tokens: self.max_tokens.max(768),
            timeout_s: self.timeout_s,
            supports_vision: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DexterConfig {
    /// Optional Dexter-1-0.8B Vision-Language-Action motor server for direct pixel click/drag/scroll.
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub timeout_s: f64,
    pub min_confidence: f64,
}

impl Default for DexterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://192.168.4.157:8767".to_string(),
            model: "dexter-1".to_string(),
            timeout_s: 4.0,
            min_confidence: 0.45,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    pub d1_omni: D1OmniConfig,
    pub qwen4: Qwen4Config,
    pub fast_model: FastModelConfig,
    pub dexter: DexterConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AsrConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub timeout_s: f64,
    pub sample_rate: u32,
    pub vad_rms_threshold: f64,
    pub silence_end_ms: u64,
    pub max_utterance_s: f64,
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "http://192.168.4.137:8010/v1".to_string(),
            model: "cohere-transcribe-2.0".to_string(),
            timeout_s: 15.0,
            sample_rate: 16000,
            vad_rms_threshold: 220.0,
            silence_end_ms: 750,
            max_utterance_s: 25.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub voice: String,
    pub response_format: String,
    pub stream: bool,
    pub sample_rate: u32,
    pub timeout_s: f64,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "http://192.168.4.137:8020/v1".to_string(),
            model: "pokka".to_string(),
            voice: "alloy".to_string(),
            response_format: "pcm".to_string(),
            stream: true,
            sample_rate: 24000,
            timeout_s: 15.0,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub asr: AsrConfig,
    pub tts: TtsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OrchestratorConfig {
    pub stuck_hash_threshold: usize,
    pub action_loop_window: usize,
    pub invalid_tool_threshold: usize,
    pub default_max_s1_steps_per_subgoal: usize,
    pub max_consecutive_s2_escalations: usize,
    pub action_log_limit: usize,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            stuck_hash_threshold: 2,
            action_loop_window: 4,
            invalid_tool_threshold: 2,
            default_max_s1_steps_per_subgoal: 8,
            max_consecutive_s2_escalations: 6,
            action_log_limit: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PerceptionConfig {
    pub max_depth: usize,
    pub max_visited_nodes: usize,
    pub max_interactive_elements: usize,
    pub max_context_elements: usize,
    pub extraction_deadline_ms: u64,
    pub min_box_size_px: i32,
    pub min_elements_before_vision: usize,
    pub settle_polls_ms: Vec<u64>,
    pub settle_deadline_ms: u64,
}

impl Default for PerceptionConfig {
    fn default() -> Self {
        Self {
            max_depth: 28,
            max_visited_nodes: 4000,
            max_interactive_elements: 180,
            max_context_elements: 25,
            extraction_deadline_ms: 150,
            min_box_size_px: 4,
            min_elements_before_vision: 3,
            settle_polls_ms: vec![35, 90, 180],
            settle_deadline_ms: 220,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    pub max_dim_s2: u32,
    pub jpeg_quality: u8,
    pub draw_som_overlay: bool,
    pub draw_grid_when_empty: bool,
    pub kde_shm_dir: String,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            max_dim_s2: 768,
            jpeg_quality: 65,
            draw_som_overlay: true,
            draw_grid_when_empty: true,
            kde_shm_dir: "/dev/shm".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ActuationConfig {
    pub ydotool_socket: String,
    pub browser_cdp_url: String,
    pub keyboard_layout: String,
    pub ascii_direct_type_max_len: usize,
    pub scale_x: f64,
    pub scale_y: f64,
    pub offset_x: i32,
    pub offset_y: i32,
    pub click_settle_delay_ms: u64,
}

impl Default for ActuationConfig {
    fn default() -> Self {
        Self {
            ydotool_socket: String::new(),
            browser_cdp_url: "http://127.0.0.1:9222".to_string(),
            keyboard_layout: "us".to_string(),
            ascii_direct_type_max_len: 80,
            scale_x: 1.0,
            scale_y: 1.0,
            offset_x: 0,
            offset_y: 0,
            click_settle_delay_ms: 15,
        }
    }
}

impl ActuationConfig {
    pub fn resolved_ydotool_socket(&self) -> PathBuf {
        let configured = (!self.ydotool_socket.is_empty()).then(|| expand_tilde(&self.ydotool_socket));
        if let Some(ref p) = configured {
            if p.exists() {
                return p.clone();
            }
        }
        let env_sock = std::env::var("YDOTOOL_SOCKET")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        if let Some(ref p) = env_sock {
            if p.exists() {
                return p.clone();
            }
        }
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
        let mut candidates = vec![
            PathBuf::from(&runtime_dir).join(".ydotool_socket"),
            PathBuf::from(&runtime_dir).join("ydotool.sock"),
            PathBuf::from("/tmp/.ydotool_socket"),
            PathBuf::from("/tmp/ydotool.sock"),
        ];
        #[cfg(unix)]
        {
            let uid = unsafe { libc::getuid() };
            candidates.push(PathBuf::from(format!("/run/user/{uid}/.ydotool_socket")));
            candidates.push(PathBuf::from(format!("/run/user/{uid}/ydotool.sock")));
        }
        for cand in &candidates {
            if cand.exists() {
                return cand.clone();
            }
        }
        configured
            .or(env_sock)
            .unwrap_or_else(|| candidates[0].clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub allow_remote_models: bool,
    pub allowed_model_hosts: Vec<String>,
    pub policy: String,
    pub confirm_backend: String,
    pub confirm_timeout_s: u64,
    pub allowed_apps: Vec<String>,
    pub corner_abort: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            allow_remote_models: false,
            allowed_model_hosts: vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "192.168.4.137".to_string(),
                "192.168.4.148".to_string(),
                "192.168.4.157".to_string(),
                "172.17.0.3".to_string(),
            ],
            policy: "confirm_high".to_string(),
            confirm_backend: "cli".to_string(),
            confirm_timeout_s: 30,
            allowed_apps: vec![
                "helium".to_string(),
                "helium-browser".to_string(),
                "firefox".to_string(),
                "chromium".to_string(),
                "brave".to_string(),
                "code".to_string(),
                "codium".to_string(),
                "dolphin".to_string(),
                "thunar".to_string(),
                "nautilus".to_string(),
                "nemo".to_string(),
                "kate".to_string(),
                "konsole".to_string(),
                "kitty".to_string(),
                "foot".to_string(),
                "alacritty".to_string(),
                "wezterm".to_string(),
                "kcalc".to_string(),
                "systemsettings".to_string(),
                "systemsettings5".to_string(),
                "discord".to_string(),
                "vesktop".to_string(),
                "spotify".to_string(),
                "feishin".to_string(),
                "steam".to_string(),
                "obs".to_string(),
                "protonvpn-app".to_string(),
                "vlc".to_string(),
            ],
            corner_abort: false,
        }
    }
}

fn is_private_lan_host(host: &str) -> bool {
    if host == "localhost" || host == "::1" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback() || ip.is_private() || ip.is_link_local();
    }
    false
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SkyCrashConfig {
    pub general: GeneralConfig,
    pub models: ModelsConfig,
    pub audio: AudioConfig,
    pub orchestrator: OrchestratorConfig,
    pub perception: PerceptionConfig,
    pub vision: VisionConfig,
    pub actuation: ActuationConfig,
    pub security: SecurityConfig,
}

impl SkyCrashConfig {
    pub fn validate_endpoints(&self) -> Result<()> {
        if self.security.allow_remote_models {
            return Ok(());
        }
        let allowed: HashSet<String> = self
            .security
            .allowed_model_hosts
            .iter()
            .map(|h| h.to_lowercase())
            .collect();
        let urls = [
            ("models.d1_omni.base_url", &self.models.d1_omni.base_url),
            ("models.qwen4.base_url", &self.models.qwen4.base_url),
            ("audio.asr.base_url", &self.audio.asr.base_url),
            ("audio.tts.base_url", &self.audio.tts.base_url),
        ];
        for (label, raw) in urls {
            let parsed = Url::parse(raw).with_context(|| format!("Invalid URL for {label}: {raw}"))?;
            let host = parsed.host_str().unwrap_or("").to_lowercase();
            if !allowed.contains(&host) && !is_private_lan_host(&host) {
                bail!(
                    "Endpoint {label}={raw:?} uses disallowed host {host:?}. Allowed: {:?} or private LAN IPs (or set security.allow_remote_models = true)",
                    self.security.allowed_model_hosts
                );
            }
        }
        Ok(())
    }
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

pub fn load_config(path: Option<&Path>) -> Result<SkyCrashConfig> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = path {
        candidates.push(p.to_path_buf());
    } else if let Ok(env_p) = std::env::var("SKY_CRASH_CONFIG") {
        if !env_p.is_empty() {
            candidates.push(expand_tilde(&env_p));
        }
    } else {
        candidates.push(PathBuf::from("config.toml"));
        candidates.push(expand_tilde("~/.config/sky-crash/config.toml"));
    }

    let cfg = if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        let raw = std::fs::read_to_string(&found)
            .with_context(|| format!("Failed reading config {}", found.display()))?;
        toml::from_str::<SkyCrashConfig>(&raw)
            .with_context(|| format!("Failed parsing TOML {}", found.display()))?
    } else {
        SkyCrashConfig::default()
    };

    cfg.validate_endpoints()?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_allows_lan_host() {
        let cfg = SkyCrashConfig::default();
        assert!(cfg.validate_endpoints().is_ok());
        assert_eq!(cfg.models.d1_omni.base_url, "http://192.168.4.137:8030");
        assert_eq!(cfg.audio.asr.base_url, "http://192.168.4.137:8010/v1");
        assert_eq!(cfg.audio.tts.base_url, "http://192.168.4.137:8020/v1");
    }

    #[test]
    fn rejects_disallowed_remote_host() {
        let mut cfg = SkyCrashConfig::default();
        cfg.models.qwen4.base_url = "https://api.openai.com/v1".to_string();
        assert!(cfg.validate_endpoints().is_err());
        cfg.security.allow_remote_models = true;
        assert!(cfg.validate_endpoints().is_ok());
    }
}
