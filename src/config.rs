//! `~/.config/sky-crash/config.toml`. Every key is optional.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub planner: Planner,
    pub dexter: Dexter,
    pub agent: Agent,
    pub maker: Maker,
    pub player: Player,
    pub asr: Asr,
    pub speech: Speech,
    pub hud: Hud,
    pub hotkeys: Hotkeys,
    pub safety: Safety,
    pub web: Web,
    #[serde(rename = "shortcut")]
    pub shortcuts: Vec<Shortcut>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Planner {
    pub url: String,
    pub model: String,
    pub image_width: u32,
    /// Find click targets with this model too. Off: Dexter-1 does all of it.
    pub click: bool,
    /// Picture width for that. Smaller is faster and misses more small icons.
    pub click_width: u32,
    pub timeout_s: f64,
    /// How many times it may look at the screen again within one command.
    pub max_looks: usize,
}

/// A larger model that sees a whole task through. Sky Crash works without it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Agent {
    /// Empty: never used. Not running: the planner does what it can.
    pub url: String,
    pub model: String,
    pub image_width: u32,
    pub timeout_s: f64,
    pub max_steps: usize,
}

/// A coding model that makes files: slides, documents, 3D models, drawings. Optional too.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Maker {
    /// Empty: never used.
    pub url: String,
    pub model: String,
    /// "off", "low", "high" or "xhigh": how long it thinks before it writes.
    pub thinking: String,
    /// How many times it looks at a 3D model and improves it.
    pub reviews: usize,
    /// Where results are saved. Empty: "Sky Crash" in your documents folder.
    pub folder: String,
    pub timeout_s: f64,
}

/// A game-playing model that plays Minecraft by itself. Optional too.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Player {
    /// Empty: never used.
    pub url: String,
    pub model: String,
    /// How long it plays when you do not say.
    pub seconds: f64,
    pub timeout_s: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dexter {
    pub url: String,
    pub timeout_s: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Asr {
    pub url: String,
    pub model: String,
    pub timeout_s: f64,
    pub sample_rate: u32,
    pub vad_rms_threshold: f64,
    pub silence_end_ms: u64,
    pub max_utterance_s: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SpeechMode {
    /// Never speaks.
    Off,
    /// Speaks results, answers, questions and problems, one or two sentences at most.
    Brief,
    /// Also speaks after key presses and scrolling, and reads long answers in full.
    Full,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Speech {
    pub mode: SpeechMode,
    pub url: String,
    pub model: String,
    pub voice: String,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hud {
    pub enabled: bool,
    pub position: Edge,
    pub margin: i32,
    /// Keep a small pill on screen while nothing is happening.
    pub show_idle: bool,
    pub font: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hotkeys {
    pub listen: String,
    pub stop: String,
    pub hud: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Safety {
    /// Ask before risky clicks and before Enter in a terminal.
    pub confirm: bool,
    pub confirm_timeout_s: u64,
    /// Moving the mouse yourself during a click stops the run (Hyprland).
    pub mouse_takeover: bool,
    /// Allow model servers outside the local network.
    pub allow_remote: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Web {
    /// `{}` is replaced by the search words.
    pub search: String,
}

/// A phrase and/or hotkey that acts at once, with no model call.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Shortcut {
    pub say: Vec<String>,
    pub hotkey: String,
    pub run: String,
    pub open: String,
    pub keys: String,
    pub write: String,
    /// Any normal command, such as "open firefox and go to github.com".
    #[serde(rename = "do")]
    pub goal: String,
}

impl Default for Planner {
    fn default() -> Self {
        Self {
            url: "http://192.168.4.144:8081/v1".into(),
            model: "lfm3-omni-2b".into(),
            image_width: 896,
            click: true,
            click_width: 1920,
            timeout_s: 12.0,
            max_looks: 6,
        }
    }
}
impl Default for Agent {
    fn default() -> Self {
        Self { url: "http://192.168.4.144:8082/v1".into(), model: "gui-owl-1.5-4b".into(), image_width: 1024, timeout_s: 60.0, max_steps: 25 }
    }
}
impl Default for Maker {
    fn default() -> Self {
        Self { url: "http://192.168.4.144:8083/v1".into(), model: "maker".into(), thinking: "off".into(), reviews: 1, folder: String::new(), timeout_s: 1200.0 }
    }
}
impl Default for Player {
    fn default() -> Self {
        Self { url: "http://192.168.4.144:8084/v1".into(), model: "script2play-4b".into(), seconds: 60.0, timeout_s: 10.0 }
    }
}
impl Default for Dexter {
    fn default() -> Self {
        Self { url: "ws://192.168.4.144:8767/ws".into(), timeout_s: 15.0 }
    }
}
impl Default for Asr {
    fn default() -> Self {
        Self {
            url: "http://192.168.4.137:8010/v1".into(),
            model: "cohere-transcribe-2.0".into(),
            timeout_s: 15.0,
            sample_rate: 16000,
            vad_rms_threshold: 220.0,
            silence_end_ms: 750,
            max_utterance_s: 25.0,
        }
    }
}
impl Default for Speech {
    fn default() -> Self {
        Self {
            mode: SpeechMode::Brief,
            url: "http://192.168.4.137:8020/v1".into(),
            model: "pokka".into(),
            voice: "alloy".into(),
            sample_rate: 24000,
        }
    }
}
impl Default for Hud {
    fn default() -> Self {
        Self { enabled: true, position: Edge::Bottom, margin: 6, show_idle: true, font: "sans-serif".into() }
    }
}
impl Default for Hotkeys {
    fn default() -> Self {
        Self { listen: "SUPER+SPACE".into(), stop: "SUPER+ESCAPE".into(), hud: "SUPER+SHIFT+SPACE".into() }
    }
}
impl Default for Safety {
    fn default() -> Self {
        Self { confirm: true, confirm_timeout_s: 20, mouse_takeover: true, allow_remote: false }
    }
}
impl Default for Web {
    fn default() -> Self {
        Self { search: "https://duckduckgo.com/?q={}".into() }
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("sky-crash/config.toml")
}

pub fn load() -> Result<Config> {
    let p = path();
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    };
    parse(&text).with_context(|| format!("in {}", p.display()))
}

pub fn parse(text: &str) -> Result<Config> {
    if text.lines().any(|l| l.trim_start().starts_with("[models.")) {
        bail!("this config is from sky-crash 0.x; move it away or run install.sh, which keeps a backup");
    }
    let c: Config = toml::from_str(text)?;
    if !c.safety.allow_remote {
        for (name, url) in
            [("planner", &c.planner.url), ("agent", &c.agent.url), ("maker", &c.maker.url), ("player", &c.player.url), ("dexter", &c.dexter.url), ("asr", &c.asr.url), ("speech", &c.speech.url)]
        {
            if !url.is_empty() && !is_local(url) {
                bail!("{name}.url {url} is outside the local network; set safety.allow_remote = true to send your screen or voice there");
            }
        }
    }
    for s in &c.shortcuts {
        let actions = [&s.run, &s.open, &s.keys, &s.write, &s.goal].iter().filter(|v| !v.is_empty()).count();
        if actions != 1 || (s.say.is_empty() && s.hotkey.is_empty()) {
            bail!("each [[shortcut]] needs `say` or `hotkey`, and exactly one of run, open, keys, write, do");
        }
    }
    Ok(c)
}

fn is_local(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let auth = rest.split(['/', '?']).next().unwrap_or("");
    let auth = auth.rsplit('@').next().unwrap_or("");
    let host = if let Some(v6) = auth.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        auth.split(':').next().unwrap_or("")
    };
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(a)) => {
            let o = a.octets();
            a.is_private() || a.is_loopback() || a.is_link_local() || (o[0] == 100 && (64..128).contains(&o[1]))
        }
        Ok(std::net::IpAddr::V6(a)) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00 || (a.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => !host.is_empty() && (!host.contains('.') || [".local", ".lan", ".home.arpa", ".ts.net"].iter().any(|s| host.ends_with(s))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_matches_defaults() {
        let c = parse(include_str!("../config.example.toml")).unwrap();
        let d = Config::default();
        assert_eq!(c.planner.url, d.planner.url);
        assert_eq!(c.dexter.url, d.dexter.url);
        assert_eq!((c.agent.url, c.agent.image_width), (d.agent.url, d.agent.image_width));
        assert_eq!((c.maker.url, c.maker.thinking, c.maker.reviews), (d.maker.url, d.maker.thinking, d.maker.reviews));
        assert_eq!((c.player.url, c.player.seconds), (d.player.url, d.player.seconds));
        assert_eq!((c.planner.click, c.planner.click_width), (d.planner.click, d.planner.click_width));
        assert_eq!(c.asr.vad_rms_threshold, d.asr.vad_rms_threshold);
        assert_eq!(c.hotkeys.listen, d.hotkeys.listen);
        assert_eq!(c.hud.margin, d.hud.margin);
        assert_eq!(c.speech.mode, d.speech.mode);
    }

    #[test]
    fn rejects_typos_old_files_and_remote_hosts() {
        assert!(parse("[planner]\nurll = \"x\"").is_err());
        assert!(parse("[models.d1_omni]\nbase_url = \"x\"").is_err());
        assert!(parse("[planner]\nurl = \"http://api.example.com/v1\"").is_err());
        assert!(parse("[planner]\nurl = \"http://192.168.1.4@evil.com/v1\"").is_err());
        assert!(parse("[planner]\nurl = \"http://172.17.0.3:8081/v1\"").is_ok());
        assert!(parse("[planner]\nurl = \"http://box.local/v1\"").is_ok());
        assert!(parse("[[shortcut]]\nsay=[\"a\"]\nrun=\"b\"\nopen=\"c\"").is_err());
    }
}
