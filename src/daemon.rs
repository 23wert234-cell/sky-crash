//! The background process: hotkeys, the control socket, listening, and one run at a time.

use crate::audio::{record, Ears, Voice};
use crate::config::{self, Config, SpeechMode};
use crate::desk::{Desk, Kind};
use crate::engine::{pretty, Engine, Report, Stop};
use crate::frame::Scaler;
use crate::hud::{Hud, Mode, OnKey};
use crate::keys::Chord;
use crate::{kde, net, reflex};
use anyhow::{bail, Context, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Holding the listen key this long means "talk while holding".
const HOLD: Duration = Duration::from_millis(450);

fn socket() -> Result<PathBuf> {
    let d = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set; run this inside your desktop session")?;
    Ok(PathBuf::from(d).join("sky-crash.sock"))
}

// ---- the command line side ----

fn dial(start: bool) -> Result<UnixStream> {
    let p = socket()?;
    if let Ok(s) = UnixStream::connect(&p) {
        return Ok(s);
    }
    if !start {
        bail!("not running; start it with: sky-crash");
    }
    let log = log_file()?;
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    for _ in 0..200 {
        std::thread::sleep(Duration::from_millis(20));
        if let Ok(s) = UnixStream::connect(&p) {
            return Ok(s);
        }
        if child.try_wait()?.is_some() {
            break;
        }
    }
    let text = std::fs::read_to_string(log_path()?).unwrap_or_default();
    bail!("it did not start. {}", text.lines().last().unwrap_or("See the log."))
}

fn log_path() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let d = std::env::var_os("XDG_STATE_HOME").map_or(home.join(".local/state"), PathBuf::from).join("sky-crash");
    std::fs::create_dir_all(&d)?;
    Ok(d.join("daemon.log"))
}

fn log_file() -> Result<std::fs::File> {
    Ok(std::fs::File::create(log_path()?)?)
}

pub fn send(line: &str, start: bool) -> Result<String> {
    let mut s = dial(start)?;
    writeln!(s, "{line}")?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let out = out.trim().to_string();
    match out.strip_prefix("error: ") {
        Some(e) => bail!("{e}"),
        None => Ok(out),
    }
}

pub fn request(goal: &str, wait: bool) -> Result<()> {
    let goal = goal.replace('\n', " ");
    let out = send(&format!("{} {goal}", if wait { "do" } else { "start-do" }), true)?;
    if wait {
        let r: serde_json::Value = serde_json::from_str(&out).context("the daemon stopped before it finished")?;
        for s in r["steps"].as_array().into_iter().flatten() {
            println!("  {}", s.as_str().unwrap_or(""));
        }
        println!("{} ({:.2} s)", r["text"].as_str().unwrap_or(""), r["seconds"].as_f64().unwrap_or(0.0));
        if r["ok"] != true {
            std::process::exit(1);
        }
    }
    Ok(())
}

pub fn restart() -> Result<()> {
    if send("quit", false).is_ok() {
        for _ in 0..100 {
            if UnixStream::connect(socket()?).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    send("start", true).map(|_| ())
}

// ---- the daemon ----

struct Listening {
    finish: Arc<AtomicBool>,
    stop: Stop,
    since: Instant,
}

struct Daemon {
    e: Engine,
    ears: Ears,
    /// The run in progress; a new one replaces it.
    job: Mutex<Stop>,
    /// Held while a run is active, so runs never overlap.
    turn: Mutex<()>,
    mic: Mutex<Option<Listening>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Daemon {
    fn run(&self, goal: &str) -> Report {
        let stop = Stop::default();
        std::mem::replace(&mut *lock(&self.job), stop.clone()).store(true, Ordering::SeqCst);
        let _turn = lock(&self.turn);
        self.e.voice.hush();
        let r = self.e.run(goal, &stop);
        eprintln!(
            "{:?} -> {} | {} step(s), {} plan(s), first action {:.0} ms, total {:.2} s",
            goal, r.text, r.steps.len(), r.plans, r.first_action * 1e3, r.seconds
        );
        r
    }

    fn stop(&self) {
        lock(&self.job).store(true, Ordering::SeqCst);
        self.e.answer(false);
        self.e.voice.hush();
        if let Some(l) = lock(&self.mic).take() {
            l.stop.store(true, Ordering::SeqCst);
            self.e.hud.show(Mode::Idle, "", "");
        }
    }

    /// The listen key went down.
    fn listen(self: &Arc<Self>) {
        if self.e.answer(true) {
            return;
        }
        let mut mic = lock(&self.mic);
        if let Some(l) = mic.as_ref() {
            l.finish.store(true, Ordering::SeqCst);
            return;
        }
        // Talking interrupts: whatever was running or being said stops.
        lock(&self.job).store(true, Ordering::SeqCst);
        self.e.voice.hush();
        let l = Listening { finish: Arc::default(), stop: Stop::default(), since: Instant::now() };
        let (finish, stop) = (l.finish.clone(), l.stop.clone());
        *mic = Some(l);
        drop(mic);
        self.e.hud.show(Mode::Listening, "Listening", "");
        let me = self.clone();
        std::thread::spawn(move || me.hear(&finish, &stop));
    }

    /// The listen key came up: after a long hold, that ends the sentence.
    fn release(&self) {
        if let Some(l) = lock(&self.mic).as_ref().filter(|l| l.since.elapsed() >= HOLD) {
            l.finish.store(true, Ordering::SeqCst);
        }
    }

    fn hear(self: &Arc<Self>, finish: &AtomicBool, stop: &Stop) {
        let (me, warm) = (self.clone(), stop.clone());
        let late = Stop::default();
        let over = late.clone();
        std::thread::spawn(move || me.e.warm(&warm, &over));
        let hud = &self.e.hud;
        let said = record(&self.e.cfg.asr, None, finish, &|| stop.load(Ordering::SeqCst), |l, _| hud.level(l));
        late.store(true, Ordering::SeqCst);
        let said = said.and_then(|w| match w {
            Some(w) if !stop.load(Ordering::SeqCst) => {
                hud.show(Mode::Thinking, "…", "");
                self.ears.transcribe(&w)
            }
            _ => Ok(String::new()),
        });
        // Stopped meanwhile: `stop` has already cleaned up.
        if stop.load(Ordering::SeqCst) {
            return;
        }
        lock(&self.mic).take();
        match said {
            Err(e) => {
                eprintln!("listening: {e:#}");
                let text = format!("{e:#}");
                hud.show(Mode::Failed, &text, "");
                self.e.voice.say(&text);
            }
            Ok(t) if t.is_empty() => hud.show(Mode::Failed, "I didn't hear anything", ""),
            Ok(t) if reflex::is_stop(&t) => {
                self.stop();
                hud.show(Mode::Done, "Stopped", "");
            }
            Ok(t) => {
                self.run(&t);
            }
        }
    }

    /// Listens for a spoken yes or no once the question has been said.
    fn hear_answer(self: &Arc<Self>, tx: Sender<bool>, stop: Stop) {
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            while me.e.voice.talking() && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(30));
            }
            while !stop.load(Ordering::SeqCst) {
                let never = AtomicBool::new(false);
                let wav = record(&me.e.cfg.asr, Some(5.0), &never, &|| stop.load(Ordering::SeqCst), |_, _| {});
                let Ok(wav) = wav else { return };
                let Some(text) = wav.and_then(|w| me.ears.transcribe(&w).ok()) else { continue };
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                if reflex::is_yes(&text) {
                    let _ = tx.send(true);
                    return;
                }
                if reflex::is_stop(&text) || reflex::norm(&text).split(' ').any(|w| ["no", "nope", "don't", "not"].contains(&w)) {
                    let _ = tx.send(false);
                    return;
                }
            }
        });
    }

    fn key(self: &Arc<Self>, id: &str, down: bool) {
        match (id, down) {
            ("listen", true) => self.listen(),
            ("listen", false) => self.release(),
            ("stop", true) => self.stop(),
            ("hud", true) => {
                self.e.hud.toggle();
            }
            (id, true) => {
                let Some(s) = id.strip_prefix("shortcut-").and_then(|n| n.parse::<usize>().ok()).and_then(|n| self.e.cfg.shortcuts.get(n)) else {
                    return;
                };
                // Go through its phrase when it has one; otherwise run its action directly.
                let me = self.clone();
                let s = s.clone();
                std::thread::spawn(move || me.shortcut(&s));
            }
            _ => {}
        }
    }

    fn shortcut(&self, s: &config::Shortcut) {
        if !s.goal.is_empty() {
            self.run(&s.goal);
        } else if let Some(p) = s.say.first() {
            self.run(p);
        } else {
            let stop = Stop::default();
            std::mem::replace(&mut *lock(&self.job), stop.clone()).store(true, Ordering::SeqCst);
            let _turn = lock(&self.turn);
            self.e.run_shortcut(s, &stop);
        }
    }

    fn serve(self: &Arc<Self>, mut s: UnixStream) -> Result<()> {
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut line = String::new();
        BufReader::new(s.try_clone()?).take(8192).read_line(&mut line)?;
        let line = line.trim();
        let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
        let reply = match cmd {
            "start" => "ok".into(),
            "listen" => {
                self.listen();
                "ok".into()
            }
            "stop" => {
                self.stop();
                "ok".into()
            }
            "yes" | "no" if self.e.answer(cmd == "yes") => "ok".into(),
            "yes" | "no" => "error: it is not asking anything".into(),
            "hud" => if self.e.hud.toggle() { "shown" } else { "hidden" }.into(),
            "speech" => {
                self.e.voice.set_mode(match rest {
                    "off" => SpeechMode::Off,
                    "full" => SpeechMode::Full,
                    _ => SpeechMode::Brief,
                });
                "ok".into()
            }
            "do" if reflex::is_stop(rest) => {
                self.stop();
                serde_json::to_string(&Report { ok: true, text: "Stopped".into(), ..Report::default() })?
            }
            "do" => serde_json::to_string(&self.run(rest))?,
            "start-do" => {
                let (me, g) = (self.clone(), rest.to_string());
                std::thread::spawn(move || me.run(&g));
                "ok".into()
            }
            "status" => {
                let (mode, title, detail) = self.e.hud.text();
                let speech = format!("{:?}", self.e.voice.mode()).to_lowercase();
                serde_json::json!({"state": mode, "title": title, "detail": detail, "speech": speech, "visible": self.e.hud.visible(), "apps": self.e.app_count()}).to_string()
            }
            "quit" => {
                self.stop();
                self.e.hud.quit();
                std::fs::remove_file(socket()?).ok();
                writeln!(s, "ok")?;
                std::thread::sleep(Duration::from_millis(60));
                std::process::exit(0);
            }
            _ => format!("error: unknown command {cmd:?}"),
        };
        writeln!(s, "{reply}")?;
        Ok(())
    }
}

/// (id, description, keys) of every hotkey in use.
fn hotkeys(cfg: &Config) -> Result<Vec<(String, String, Chord)>> {
    let h = &cfg.hotkeys;
    let mut v = vec![
        ("listen".to_string(), "Talk to Sky Crash".to_string(), h.listen.clone()),
        ("stop".into(), "Stop Sky Crash".into(), h.stop.clone()),
        ("hud".into(), "Show or hide the HUD".into(), h.hud.clone()),
    ];
    for (i, s) in cfg.shortcuts.iter().enumerate() {
        let what = [&s.goal, &s.run, &s.open, &s.keys, &s.write].into_iter().find(|v| !v.is_empty()).cloned().unwrap_or_default();
        v.push((format!("shortcut-{i}"), s.say.first().cloned().unwrap_or(what), s.hotkey.clone()));
    }
    v.into_iter().filter(|k| !k.2.is_empty()).map(|(a, b, k)| Ok((a, b, Chord::parse(&k)?))).collect()
}

fn bind_hyprland(h: &crate::hypr::Hypr, keys: &[(String, String, Chord)], cfg: &Config) -> Vec<String> {
    let mut bad = vec![];
    for (id, _, c) in keys {
        match h.bind(c, id) {
            Ok(true) => {}
            Ok(false) => {
                let k = match id.as_str() {
                    "listen" => &cfg.hotkeys.listen,
                    "stop" => &cfg.hotkeys.stop,
                    "hud" => &cfg.hotkeys.hud,
                    _ => c.name,
                };
                bad.push(format!("{} is already used by your Hyprland config, so {id} has no hotkey; change it in {}", pretty(k), config::path().display()));
            }
            Err(e) => bad.push(format!("{e:#}")),
        }
    }
    bad
}

pub fn run() -> Result<()> {
    let sock = socket()?;
    if UnixStream::connect(&sock).is_ok() {
        bail!("already running");
    }
    let cfg = config::load()?;
    let keys = hotkeys(&cfg)?;
    let desk = Desk::open()?;
    let (kind, hypr) = (desk.kind, desk.hypr.clone());
    eprintln!("{}", desk.describe());

    let (tx, rx) = channel::<(String, bool)>();
    let tx = Mutex::new(tx);
    let on_key: OnKey = Arc::new(move |id, down| {
        let _ = lock(&tx).send((id.to_string(), down));
    });
    let hint = if cfg.hotkeys.listen.is_empty() { "Sky Crash".into() } else { format!("{} to talk", pretty(&cfg.hotkeys.listen)) };
    let labels = keys.iter().map(|k| (k.0.clone(), k.1.clone())).collect();
    let hud = Hud::start(cfg.hud.clone(), hint, labels, on_key.clone())?;
    let voice = Voice::new(cfg.speech.clone());
    let d = Arc::new(Daemon {
        ears: Ears::new(cfg.asr.clone()),
        e: Engine::new(cfg.clone(), desk, hud, voice),
        job: Mutex::default(),
        turn: Mutex::new(()),
        mic: Mutex::new(None),
    });
    let me = Arc::downgrade(&d);
    let _ = d.e.hear_answer.set(Box::new(move |tx, stop| {
        if let Some(d) = me.upgrade() {
            d.hear_answer(tx, stop);
        }
    }));

    // Bind the socket before the hotkeys: whoever wins it is the one daemon.
    std::fs::remove_file(&sock).ok();
    let listener = UnixListener::bind(&sock).with_context(|| format!("creating {}", sock.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;

    let k = d.clone();
    std::thread::spawn(move || rx.iter().for_each(|(id, down)| k.key(&id, down)));

    match (kind, hypr) {
        (_, Some(h)) => {
            let warn = |bad: Vec<String>, d: &Daemon| {
                bad.iter().for_each(|b| eprintln!("{b}"));
                if let Some(b) = bad.first() {
                    d.e.hud.show(Mode::Failed, b, "");
                }
            };
            warn(bind_hyprland(&h, &keys, &cfg), &d);
            let d = d.clone();
            std::thread::spawn(move || {
                // A config reload clears bindings made at run time.
                let r = h.events(|e| {
                    if e == "configreloaded" {
                        warn(bind_hyprland(&h, &keys, &cfg), &d);
                    }
                });
                eprintln!("Hyprland events ended: {r:?}");
            });
        }
        (Kind::Kde, _) => {
            let d = d.clone();
            std::thread::spawn(move || {
                let hud = d.e.hud.clone();
                if let Err(e) = kde::hotkeys(&keys, |id, down| on_key(id, down), |w| hud.show(Mode::Failed, &w, "")) {
                    eprintln!("hotkeys: {e:#}");
                    hud.show(Mode::Failed, "Hotkeys are not available; use sky-crash listen", "");
                }
            });
        }
        _ => eprintln!("no global hotkeys on this compositor; bind keys to `sky-crash listen` and `sky-crash stop`"),
    }

    let refresh = d.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(300));
        refresh.e.reload_apps();
    });

    eprintln!("ready");
    for s in listener.incoming() {
        let (Ok(s), d) = (s, d.clone()) else { continue };
        std::thread::spawn(move || {
            if let Err(e) = d.serve(s) {
                eprintln!("control socket: {e:#}");
            }
        });
    }
    Ok(())
}

// ---- checks ----

pub fn doctor() -> Result<()> {
    let mut bad = 0;
    let mut line = |ok: bool, what: &str, detail: String| {
        println!("{} {what}{}{detail}", if ok { "ok  " } else { "FAIL" }, if detail.is_empty() { "" } else { ": " });
        bad += !ok as i32;
    };
    let cfg = match config::load() {
        Ok(c) => {
            line(true, "config", config::path().display().to_string());
            c
        }
        Err(e) => {
            line(false, "config", format!("{e:#}"));
            Config::default()
        }
    };
    match Desk::open() {
        Ok(d) => {
            line(true, "desktop", d.describe());
            match d.capture() {
                Ok(s) => line(true, "screenshot", format!("{}x{}", s.w, s.h)),
                Err(e) => line(false, "screenshot", format!("{e:#}")),
            }
        }
        Err(e) => line(false, "desktop", format!("{e:#}")),
    }
    for (n, u) in [("planner", &cfg.planner.url), ("dexter", &cfg.dexter.url), ("voice input", &cfg.asr.url), ("speech", &cfg.speech.url)] {
        line(net::healthy(u), n, u.clone());
    }
    // Optional, so its absence is not a fault.
    if !cfg.agent.url.is_empty() {
        let state = if net::healthy(&cfg.agent.url) { "" } else { " (not running; long tasks use the planner alone)" };
        line(true, "task model", format!("{}{state}", cfg.agent.url));
    }
    if !cfg.maker.url.is_empty() {
        let state = if net::healthy(&cfg.maker.url) { "" } else { " (not running; it makes slides, models and drawings)" };
        line(true, "maker model", format!("{}{state}", cfg.maker.url));
    }
    if !cfg.player.url.is_empty() {
        let state = if net::healthy(&cfg.player.url) { "" } else { " (not running; it plays Minecraft by itself)" };
        line(true, "minecraft model", format!("{}{state}", cfg.player.url));
    }
    let has = |t: &str| std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(t).is_file()));
    for (what, tools) in [("microphone", ["pw-record", "parec", "arecord"]), ("speaker", ["pw-play", "paplay", "aplay"])] {
        let t = tools.iter().find(|t| has(t));
        line(t.is_some(), what, t.map_or(format!("install one of {}", tools.join(", ")), |t| t.to_string()));
    }
    line(has("xdg-open"), "web links", "xdg-open".into());
    line(send("status", false).is_ok(), "daemon", "start it with: sky-crash".into());
    if bad > 0 {
        bail!("{bad} problem(s)");
    }
    Ok(())
}

pub fn bench() -> Result<()> {
    let cfg = config::load()?;
    let desk = Desk::open()?;
    println!("{}", desk.describe());
    let mut sc = Scaler::new();
    let time = |name: &str, n: usize, f: &mut dyn FnMut() -> Result<()>| -> Result<()> {
        let mut t = vec![];
        for _ in 0..n {
            let a = Instant::now();
            f()?;
            t.push(a.elapsed().as_secs_f64() * 1e3);
        }
        t.sort_by(f64::total_cmp);
        println!("{name:34} median {:8.2} ms   worst {:8.2} ms", t[n / 2], t[n - 1]);
        Ok(())
    };
    let shot = desk.capture()?;
    let view = sc.dexter(&shot, None)?;
    let jpeg = sc.planner(&shot, cfg.planner.image_width)?;
    time("screenshot", 30, &mut || desk.capture().map(|_| ()))?;
    time("picture for the planner", 30, &mut || sc.planner(&shot, cfg.planner.image_width).map(|_| ()))?;
    time("picture for Dexter-1", 30, &mut || sc.dexter(&shot, None).map(|_| ()))?;
    time("focused window", 30, &mut || {
        desk.active_window();
        Ok(())
    })?;
    let apps = crate::apps::Apps::load();
    time("understanding an instant phrase", 200, &mut || {
        reflex::parse("open firefox and go to github.com", &apps, &cfg);
        Ok(())
    })?;
    time("command round trip to the daemon", 30, &mut || send("status", true).map(|_| ()))?;
    let p = crate::planner::Planner::new(cfg.planner.clone());
    let ask = crate::planner::Ask { goal: "scroll down in this window", window: "", done: &[], apps: &[], jpeg: &jpeg, must_act: false, answer: false };
    p.warm(&jpeg)?;
    time("planner, first step", 5, &mut || p.plan(&ask, &|| false, &mut |_| false))?;
    let mut d = crate::dexter::Dexter::new(cfg.dexter.clone());
    time("Dexter-1, a new screen", 3, &mut || d.prefetch(view.clone(), (0.5, 0.5), &|| Ok(())))?;
    Ok(())
}
