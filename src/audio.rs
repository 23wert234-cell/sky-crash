//! Voice in (Cohere Transcribe) and voice out (Pokka).
//!
//! Recording behaves as it did in 0.x: the same recorders, adaptive threshold, 300 ms of
//! pre-roll and silence cut-off.

use crate::config::{Asr, Speech, SpeechMode};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn rms(chunk: &[u8]) -> f64 {
    let n = chunk.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = chunk.chunks_exact(2).map(|p| (i16::from_le_bytes([p[0], p[1]]) as f64).powi(2)).sum();
    (sum / n as f64).sqrt()
}

pub fn wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let mut w = Vec::with_capacity(44 + pcm.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    w.extend_from_slice(pcm);
    w
}

/// Starts the first tool in the list that is installed.
fn first(tools: &[(&'static str, Vec<String>)], input: bool) -> Result<(Child, &'static str)> {
    for (name, args) in tools {
        let mut c = Command::new(name);
        c.args(args).stderr(Stdio::piped());
        if input {
            c.stdin(Stdio::piped()).stdout(Stdio::null());
        } else {
            c.stdin(Stdio::null()).stdout(Stdio::piped());
        }
        match c.spawn() {
            Ok(c) => return Ok((c, name)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("starting {name}")),
        }
    }
    bail!("none of these is installed: {}", tools.iter().map(|t| t.0).collect::<Vec<_>>().join(", "))
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// Kills the child when dropped, so no path can leave a recorder or player running.
struct Reap(Child);
impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Decides where speech starts and ends, 50 ms at a time.
struct Vad {
    silence_ms: u64,
    ceiling: f64,
    threshold: f64,
    cal: (u32, f64),
    speaking: bool,
    quiet_ms: u64,
    pcm: Vec<u8>,
    pre: VecDeque<Vec<u8>>,
    all: Vec<u8>,
}

impl Vad {
    fn new(cfg: &Asr) -> Self {
        Self {
            silence_ms: cfg.silence_end_ms.clamp(450, 2000),
            ceiling: cfg.vad_rms_threshold.max(160.0),
            threshold: cfg.vad_rms_threshold.clamp(120.0, 380.0),
            cal: (0, 0.0),
            speaking: false,
            quiet_ms: 0,
            pcm: vec![],
            pre: VecDeque::new(),
            all: vec![],
        }
    }

    /// Returns true once the utterance is over.
    fn push(&mut self, chunk: &[u8], ms: u64) -> bool {
        let level = rms(chunk);
        if self.cal.0 < 4 {
            self.cal = (self.cal.0 + 1, self.cal.1 + level);
            if self.cal.0 == 4 {
                self.threshold = (self.cal.1 / 4.0 * 2.4 + 45.0).clamp(110.0, 420.0).min(self.ceiling);
            }
        }
        if level >= self.threshold {
            if !self.speaking {
                self.speaking = true;
                self.pre.drain(..).for_each(|p| self.pcm.extend_from_slice(&p));
            }
            self.quiet_ms = 0;
        } else {
            self.quiet_ms += ms;
        }
        if self.speaking {
            self.pcm.extend_from_slice(chunk);
            return self.quiet_ms >= self.silence_ms && self.pcm.len() >= 6400;
        }
        if self.pre.len() >= 6 {
            self.pre.pop_front();
        }
        self.pre.push_back(chunk.to_vec());
        if self.all.len() < 320_000 {
            self.all.extend_from_slice(chunk);
        }
        false
    }
}

/// Records one utterance. None when nothing was said. `finish` ends it early, as when a held
/// key is let go; `cancel` throws it away.
pub fn record(
    cfg: &Asr,
    max_s: Option<f64>,
    finish: &AtomicBool,
    cancel: &dyn Fn() -> bool,
    mut on_level: impl FnMut(f64, bool),
) -> Result<Option<Vec<u8>>> {
    let r = cfg.sample_rate.to_string();
    let (child, name) = first(
        &[
            // Without --raw, pw-record writes a big-endian .au file.
            ("pw-record", args(&["--raw", "--rate", &r, "--channels", "1", "--format", "s16", "-"])),
            ("parec", args(&["--raw", &format!("--rate={r}"), "--channels=1", "--format=s16le"])),
            ("arecord", args(&["-q", "-f", "S16_LE", "-r", &r, "-c", "1", "-t", "raw", "-"])),
        ],
        false,
    )?;
    let mut child = Reap(child);
    let mut out = child.0.stdout.take().context("no recorder output")?;
    let max = Duration::from_secs_f64(max_s.unwrap_or(cfg.max_utterance_s).min(25.0));
    let wait = max.min(Duration::from_secs(8));
    let t0 = Instant::now();
    let mut vad = Vad::new(cfg);
    let mut held = false;
    let mut total = 0;
    let mut chunk = vec![0u8; (cfg.sample_rate as usize / 20) * 2];
    let mut fill = 0;
    loop {
        if cancel() {
            return Ok(None);
        }
        if finish.load(Ordering::Relaxed) {
            held = true;
            break;
        }
        if t0.elapsed() >= max || (!vad.speaking && t0.elapsed() >= wait) {
            break;
        }
        let mut p = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, 100) } <= 0 {
            continue;
        }
        let n = out.read(&mut chunk[fill..])?;
        if n == 0 {
            break;
        }
        total += n;
        fill += n;
        if fill < chunk.len() {
            continue;
        }
        fill = 0;
        on_level(rms(&chunk), vad.speaking);
        if vad.push(&chunk, 50) {
            break;
        }
    }
    if total == 0 {
        let _ = child.0.kill();
        let mut e = String::new();
        if let Some(mut s) = child.0.stderr.take() {
            let _ = s.read_to_string(&mut e);
        }
        bail!("no sound from the microphone ({name}: {})", if e.trim().is_empty() { "check wpctl status" } else { e.trim() });
    }
    let mut pcm = vad.pcm;
    if held {
        pcm.extend_from_slice(&chunk[..fill & !1]);
        // The key says there was speech, even if it was too quiet for the threshold.
        if pcm.len() < 6400 && vad.all.len() >= 6400 {
            pcm = vad.all;
        }
    }
    Ok((pcm.len() >= 6400).then(|| wav(&pcm, cfg.sample_rate)))
}

pub struct Ears {
    cfg: Asr,
    http: ureq::Agent,
}

impl Ears {
    pub fn new(cfg: Asr) -> Self {
        let http = crate::net::agent(cfg.timeout_s);
        Self { cfg, http }
    }

    pub fn transcribe(&self, wav: &[u8]) -> Result<String> {
        const B: &str = "----skycrash7d9f3c";
        let mut body = Vec::with_capacity(wav.len() + 512);
        for (k, v) in [("model", self.cfg.model.as_str()), ("response_format", "json")] {
            body.extend_from_slice(format!("--{B}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
        }
        body.extend_from_slice(
            format!("--{B}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"goal.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(wav);
        body.extend_from_slice(format!("\r\n--{B}--\r\n").as_bytes());
        let base = self.cfg.url.trim_end_matches('/');
        let send = |url: String, kind: &str, body: &[u8]| -> Result<String> {
            let mut r = self.http.post(&url).header("Content-Type", kind).send(body).context("speech recognition is not reachable")?;
            let status = r.status();
            let text = r.body_mut().read_to_string()?;
            if !status.is_success() {
                bail!("speech recognition error {status}: {}", text.chars().take(160).collect::<String>());
            }
            let v: Value = serde_json::from_str(&text).context("bad reply from speech recognition")?;
            let t = v.get("text").or(v.get("transcript")).and_then(Value::as_str).context("speech recognition sent no text")?;
            Ok(t.trim().to_string())
        };
        send(format!("{base}/audio/transcriptions"), &format!("multipart/form-data; boundary={B}"), &body).or_else(|e| {
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::STANDARD.encode(wav);
            send(format!("{}/transcribe", crate::net::root(base)), "application/json", json!({"audio_b64": b64}).to_string().as_bytes()).map_err(|_| e)
        })
    }
}

/// Speaks one thing at a time. Saying something new, or `hush`, cuts off the last.
#[derive(Clone)]
pub struct Voice {
    cfg: Speech,
    http: ureq::Agent,
    turn: Arc<AtomicU64>,
    mode: Arc<Mutex<SpeechMode>>,
    talking: Arc<AtomicU64>,
}

impl Voice {
    pub fn new(cfg: Speech) -> Self {
        let mode = Arc::new(Mutex::new(cfg.mode));
        Self { http: crate::net::agent(60.0), cfg, turn: Arc::default(), mode, talking: Arc::default() }
    }

    pub fn mode(&self) -> SpeechMode {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn set_mode(&self, m: SpeechMode) {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = m;
        if m == SpeechMode::Off {
            self.hush();
        }
    }
    pub fn hush(&self) {
        self.turn.fetch_add(1, Ordering::SeqCst);
    }
    pub fn talking(&self) -> bool {
        self.talking.load(Ordering::SeqCst) > 0
    }

    /// Speaks in the background. Failures only reach the log: the HUD shows the text anyway.
    pub fn say(&self, text: &str) {
        let mode = self.mode();
        if mode == SpeechMode::Off || text.trim().is_empty() {
            return;
        }
        let text = if mode == SpeechMode::Brief { brief(text) } else { spoken(text) };
        let me = self.turn.fetch_add(1, Ordering::SeqCst) + 1;
        let v = self.clone();
        v.talking.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            if let Err(e) = v.play(&text, me) {
                eprintln!("speech: {e:#}");
            }
            v.talking.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn play(&self, text: &str, me: u64) -> Result<()> {
        let live = || self.turn.load(Ordering::SeqCst) == me;
        let url = format!("{}/audio/speech", self.cfg.url.trim_end_matches('/'));
        let body = json!({"model": self.cfg.model, "input": text, "voice": self.cfg.voice, "response_format": "pcm", "stream": true});
        let r = self.http.post(&url).header("Content-Type", "application/json").send(body.to_string().as_bytes()).context("speech is not reachable")?;
        if !r.status().is_success() {
            bail!("speech error {}", r.status());
        }
        let mut src = r.into_body().into_reader();
        let mut buf = vec![0u8; 4800];
        let mut have = 0;
        while have < 44 {
            match src.read(&mut buf[have..])? {
                0 => break,
                n => have += n,
            }
        }
        if !live() || have == 0 {
            return Ok(());
        }
        let (skip, rate, ch) = header(&buf[..have]).unwrap_or((0, self.cfg.sample_rate, 1));
        let (r, c) = (rate.to_string(), ch.to_string());
        let (child, name) = first(
            &[
                ("pw-play", args(&["--raw", "--rate", &r, "--channels", &c, "--format", "s16", "-"])),
                ("paplay", args(&["--raw", &format!("--rate={r}"), &format!("--channels={c}"), "--format=s16le"])),
                ("aplay", args(&["-q", "-f", "S16_LE", "-r", &r, "-c", &c, "-t", "raw", "-"])),
            ],
            true,
        )?;
        let mut child = Reap(child);
        let mut sink = child.0.stdin.take().context("no player input")?;
        // Reading runs ahead of playback, so the server is never held up.
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        tx.send(buf[skip.min(have)..have].to_vec())?;
        std::thread::spawn(move || {
            for b in rx {
                if sink.write_all(&b).is_err() {
                    return;
                }
            }
        });
        while live() {
            match src.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    // The player is gone; its exit status below says why.
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
        drop(tx);
        while live() {
            if let Some(status) = child.0.try_wait()? {
                if !status.success() {
                    bail!("{name} could not play it ({status})");
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

/// (offset of the samples, rate, channels) when the server sent a WAV after all.
fn header(b: &[u8]) -> Option<(usize, u32, u16)> {
    if b.len() < 44 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return None;
    }
    let (mut rate, mut ch, mut p) = (24000, 1, 12);
    while p + 8 <= b.len() {
        let n = u32::from_le_bytes([b[p + 4], b[p + 5], b[p + 6], b[p + 7]]) as usize;
        let id = &b[p..p + 4];
        p += 8;
        if id == b"fmt " && p + 8 <= b.len() {
            ch = u16::from_le_bytes([b[p + 2], b[p + 3]]);
            rate = u32::from_le_bytes([b[p + 4], b[p + 5], b[p + 6], b[p + 7]]);
        } else if id == b"data" {
            return Some((p, rate, ch));
        }
        p = p.saturating_add(n + (n & 1));
    }
    Some((44, rate, ch))
}

/// Removes what sounds bad aloud.
fn spoken(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '*' | '`' | '#' | '_' | '"')).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most two sentences and about 180 characters.
fn brief(s: &str) -> String {
    let s = spoken(s);
    let c: Vec<(usize, char)> = s.char_indices().collect();
    let mut ends = c.windows(2).filter(|w| matches!(w[0].1, '.' | '!' | '?') && w[1].1 == ' ').map(|w| w[1].0);
    let (one, two) = (ends.next(), ends.next());
    let cut = match two {
        Some(t) if t <= 180 => t,
        _ => one.filter(|_| s.len() > 180).unwrap_or(s.len()),
    };
    s[..cut].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(level: i16) -> Vec<u8> {
        (0..800).flat_map(|i| if i % 2 == 0 { level } else { -level }.to_le_bytes()).collect()
    }

    #[test]
    fn vad_keeps_the_start_and_cuts_after_silence() {
        let mut v = Vad::new(&Asr::default());
        for _ in 0..10 {
            assert!(!v.push(&tone(30), 50));
        }
        for _ in 0..8 {
            assert!(!v.push(&tone(2000), 50));
        }
        let quiet = (1..40).find(|_| v.push(&tone(30), 50)).unwrap();
        assert_eq!(quiet, 15);
        // 6 chunks of pre-roll, 8 of speech, 15 of silence.
        assert_eq!(v.pcm.len(), (6 + 8 + 15) * 1600);
    }

    #[test]
    fn wav_headers_round_trip() {
        assert_eq!(header(&wav(&[0; 64], 16000)), Some((44, 16000, 1)));
        assert_eq!(header(&[0; 64]), None);
    }

    #[test]
    fn brief_replies_stay_short() {
        assert_eq!(brief("It costs $3.20."), "It costs $3.20.");
        assert_eq!(brief("One. Two. Three."), "One. Two.");
        assert_eq!(brief("**Bold** `x`"), "Bold x");
        assert!(brief(&format!("Short one. {}", "word ".repeat(80))).len() < 20);
    }
}
