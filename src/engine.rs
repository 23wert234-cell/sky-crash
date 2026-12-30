//! Runs one command from words to finished.

use crate::apps::{spawn, Apps};
use crate::audio::Voice;
use crate::config::Config;
use crate::desk::{Desk, Kind, Shot, Window, LEFT, RIGHT};
use crate::dexter::{Body, Dexter, Gesture};
use crate::frame::{diff, Scaler, View};
use crate::hud::{Hud, Mode};
use crate::keys::Chord;
use crate::planner::{Ask, Planner};
use crate::reflex;
use crate::step::{Desktop, Step};
use anyhow::{bail, Context, Result};
use regex::Regex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// Stops a run from any thread.
pub type Stop = Arc<AtomicBool>;

/// Listens for a spoken yes or no and sends it, until told to stop.
pub type HearAnswer = Box<dyn Fn(Sender<bool>, Stop) + Send + Sync>;

pub struct Engine {
    pub cfg: Config,
    pub hud: Hud,
    pub voice: Voice,
    pub planner: Planner,
    desk: RwLock<Arc<Desk>>,
    dexter: Mutex<Dexter>,
    scaler: Mutex<Scaler>,
    apps: RwLock<Apps>,
    /// Where a pending question wants its answer.
    asked: Mutex<Option<Sender<bool>>>,
    /// Listens for a spoken yes or no; set by the daemon.
    pub hear_answer: OnceLock<HearAnswer>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Report {
    pub ok: bool,
    pub text: String,
    pub steps: Vec<String>,
    pub seconds: f64,
    /// Time until the first action started.
    pub first_action: f64,
    pub plans: usize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why a run ended before it was finished, when that is not a fault.
#[derive(Debug)]
struct Halt(String);
impl std::fmt::Display for Halt {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Halt {}

struct Hands<'a> {
    e: &'a Engine,
    desk: Arc<Desk>,
    stop: &'a Stop,
    window: Window,
    /// Where we last put the pointer.
    put: Option<(f64, f64)>,
}

impl Hands<'_> {
    fn mine(&self) -> Result<()> {
        if !self.e.cfg.safety.mouse_takeover {
            return Ok(());
        }
        if let (Some(p), Some(c)) = (self.put, self.desk.real_cursor()) {
            if (p.0 - c.0).hypot(p.1 - c.1) > 60.0 {
                bail!(Halt("Stopped: you moved the mouse".into()));
            }
        }
        Ok(())
    }
}

impl Body for Hands<'_> {
    fn view(&mut self) -> Result<View> {
        let shot = self.e.shot()?;
        lock(&self.e.scaler).dexter(&shot, self.window.rect.as_ref())
    }
    fn cursor(&self) -> Option<(f64, f64)> {
        self.desk.cursor()
    }
    fn glide(&mut self, x: f64, y: f64) -> Result<()> {
        self.check()?;
        self.mine()?;
        // One stop on the way: menus and hover states expect movement, not a teleport.
        if let Some((a, b)) = self.desk.cursor() {
            if (a - x).hypot(b - y) > 4.0 {
                self.desk.move_to(a + (x - a) * 0.8, b + (y - b) * 0.8).ok();
                std::thread::sleep(Duration::from_millis(6));
            }
        }
        self.desk.move_to(x, y)?;
        self.put = Some((x, y));
        std::thread::sleep(Duration::from_millis(12));
        Ok(())
    }
    fn button(&mut self, right: bool, down: bool) -> Result<()> {
        self.desk.button(if right { RIGHT } else { LEFT }, down)
    }
    fn click(&mut self, right: bool, times: u32) -> Result<()> {
        self.check()?;
        self.mine()?;
        self.desk.click(if right { RIGHT } else { LEFT }, times)
    }
    fn check(&self) -> Result<()> {
        halted(self.stop)
    }
}

fn halted(stop: &Stop) -> Result<()> {
    if stop.load(Ordering::SeqCst) {
        bail!(Halt("Stopped".into()));
    }
    Ok(())
}

impl Engine {
    pub fn new(cfg: Config, desk: Desk, hud: Hud, voice: Voice) -> Self {
        Self {
            planner: Planner::new(cfg.planner.clone()),
            dexter: Mutex::new(Dexter::new(cfg.dexter.clone())),
            scaler: Mutex::new(Scaler::new()),
            apps: RwLock::new(Apps::load()),
            desk: RwLock::new(Arc::new(desk)),
            asked: Mutex::new(None),
            hear_answer: OnceLock::new(),
            cfg,
            hud,
            voice,
        }
    }

    pub fn desk(&self) -> Arc<Desk> {
        self.desk.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn reload_apps(&self) {
        let a = Apps::load();
        *self.apps.write().unwrap_or_else(|e| e.into_inner()) = a;
    }

    /// A screenshot without our own HUD in it.
    pub fn shot(&self) -> Result<Shot> {
        let mut shot = match self.desk().capture() {
            Ok(s) => s,
            Err(first) => {
                // Monitors may have been plugged in or out; start over once.
                let fresh = Desk::open().map_err(|_| first)?;
                *self.desk.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(fresh);
                self.desk().capture()?
            }
        };
        if self.desk().kind != Kind::Kde {
            if let Some(r) = self.hud.rect() {
                shot.mask(&r);
            }
        }
        Ok(shot)
    }

    fn thumb(&self) -> Result<Vec<u8>> {
        let s = self.shot()?;
        lock(&self.scaler).thumb(&s)
    }

    /// Shows the screen to both models while the user is still talking.
    /// Skipped once the talking is over: both models share a GPU, and the real request comes first.
    pub fn warm(&self, stop: &Stop, late: &Stop) {
        let go = || -> Result<()> {
            let shot = self.shot()?;
            let jpeg = lock(&self.scaler).planner(&shot, self.cfg.planner.image_width)?;
            self.planner.warm(&jpeg)?;
            halted(late)?;
            let desk = self.desk();
            let win = desk.active_window();
            let view = lock(&self.scaler).dexter(&shot, win.rect.as_ref())?;
            let at = desk.cursor().map_or((0.5, 0.5), |(x, y)| view.locate(x, y));
            self.prefetch(view, at, stop)
        };
        // Only a head start: if it fails, the run itself reports the problem.
        let _ = go();
    }

    fn prefetch(&self, view: View, at: (f64, f64), stop: &Stop) -> Result<()> {
        // When the model is busy, a run has it.
        let Ok(mut d) = self.dexter.try_lock() else { return Ok(()) };
        d.prefetch(view, at, &|| halted(stop))
    }

    /// Answers a pending question. False when there is none.
    pub fn answer(&self, yes: bool) -> bool {
        match lock(&self.asked).take() {
            Some(tx) => tx.send(yes).is_ok(),
            None => false,
        }
    }

    pub fn run(&self, goal: &str, stop: &Stop) -> Report {
        let t0 = Instant::now();
        let mut r = Report::default();
        let title = goal.trim().to_string();
        self.hud.show(Mode::Thinking, &title, "");
        let apps = self.apps.read().unwrap_or_else(|e| e.into_inner());
        let result = (|| -> Result<String> {
            let shortcut = reflex::shortcut(&self.cfg, goal).map(|i| &self.cfg.shortcuts[i]);
            let goal = shortcut.map(|s| s.goal.as_str()).filter(|g| !g.is_empty()).unwrap_or(goal);
            let quick = shortcut.and_then(reflex::shortcut_steps).or_else(|| reflex::parse(goal, &apps, &self.cfg));
            if let Some(steps) = quick {
                r.first_action = t0.elapsed().as_secs_f64();
                let last = steps.len();
                for (i, s) in steps.iter().enumerate() {
                    halted(stop)?;
                    self.hud.show(Mode::Acting, &title, &s.show());
                    // The user's own shortcuts were approved when they wrote them.
                    self.perform(s, goal, &apps, stop, shortcut.is_some(), i + 1 < last)?;
                    r.steps.push(s.show());
                }
                return Ok("Done".into());
            }
            let Some(parts) = reflex::parts(goal) else { return self.pursue(goal, &title, &apps, stop, &mut r, t0) };
            let mut last = String::new();
            for (i, part) in parts.iter().enumerate() {
                halted(stop)?;
                if let Some(steps) = reflex::parse(part, &apps, &self.cfg) {
                    for s in steps {
                        self.hud.show(Mode::Acting, &title, &s.show());
                        self.perform(&s, part, &apps, stop, false, i + 1 < parts.len())?;
                        r.steps.push(s.show());
                    }
                    last = "Done".into();
                } else {
                    let mut own = Report::default();
                    let done = self.pursue(part, &title, &apps, stop, &mut own, t0);
                    if r.steps.is_empty() {
                        r.first_action = own.first_action;
                    }
                    r.plans += own.plans;
                    r.steps.append(&mut own.steps);
                    last = done?;
                    if i + 1 < parts.len() {
                        self.settle(stop)?;
                    }
                }
            }
            Ok(last)
        })();
        self.desk().release_all();
        r.seconds = t0.elapsed().as_secs_f64();
        match result {
            Ok(text) => {
                self.hud.show(Mode::Done, &text, &title);
                let finished = text == "Done";
                if !finished || self.voice.mode() == crate::config::SpeechMode::Full {
                    self.voice.say(&text);
                }
                (r.ok, r.text) = (true, text);
            }
            Err(e) => {
                let halt = e.downcast_ref::<Halt>().map(|h| h.0.clone());
                let text = halt.clone().unwrap_or_else(|| sentence(&format!("{e:#}")));
                self.hud.show(Mode::Failed, &text, &title);
                if halt.is_none() {
                    self.voice.say(&text);
                }
                r.text = text;
            }
        }
        r
    }

    /// Runs a hotkey-only shortcut.
    pub fn run_shortcut(&self, s: &crate::config::Shortcut, stop: &Stop) {
        let apps = self.apps.read().unwrap_or_else(|e| e.into_inner());
        for step in reflex::shortcut_steps(s).into_iter().flatten() {
            match self.perform(&step, "", &apps, stop, true, false) {
                Ok(()) => self.hud.show(Mode::Done, &step.show(), ""),
                Err(e) => self.hud.show(Mode::Failed, &sentence(&format!("{e:#}")), ""),
            }
        }
    }

    /// Looks, plans, acts, and looks again until the planner says it is finished.
    fn pursue(&self, goal: &str, title: &str, apps: &Apps, stop: &Stop, r: &mut Report, t0: Instant) -> Result<String> {
        let names = apps.mentioned(goal);
        let (mut unchanged, mut must_act) = (0, false);
        for _ in 0..self.cfg.planner.max_looks {
            halted(stop)?;
            self.hud.show(Mode::Thinking, title, r.steps.last().map(String::as_str).unwrap_or(""));
            let shot = self.shot()?;
            let win = self.desk().active_window();
            // Reading small print needs a sharper picture than finding a button.
            let width = if is_question(goal) { self.cfg.planner.image_width.max(1280) } else { self.cfg.planner.image_width };
            let (jpeg, before) = {
                let mut s = lock(&self.scaler);
                (s.planner(&shot, width)?, s.thumb(&shot)?)
            };
            drop(shot);
            let window = if win.class.is_empty() { win.title } else { format!("{} ({})", win.title, win.class) };
            r.plans += 1;
            let past = r.steps.clone();
            let mut end = None;
            let known = r.steps.len();
            // The plan streams in on its own thread, so a later step never waits for text
            // that arrived while an earlier one was being carried out.
            std::thread::scope(|scope| -> Result<()> {
                let (tx, rx) = channel::<Result<Step>>();
                let over = Arc::new(AtomicBool::new(false));
                let quit = over.clone();
                let (past, names, jpeg) = (&past, &names, &jpeg);
                scope.spawn(move || {
                    let ask = Ask { goal, window: &window, done: past, apps: names, jpeg, must_act };
                    let stopped = || stop.load(Ordering::SeqCst) || quit.load(Ordering::SeqCst);
                    if let Err(e) = self.planner.plan(&ask, &stopped, &mut |s| tx.send(Ok(s)).is_ok()) {
                        let _ = tx.send(Err(e));
                    }
                });
                let _guard = SetOnDrop(over);
                while let Some(step) = next(&rx, stop)? {
                    let step = step?;
                    match step {
                        Step::Done | Step::Look | Step::Answer(_) => {
                            end = Some(step);
                            break;
                        }
                        _ => {}
                    }
                    let shown = step.show();
                    if r.steps.last() == Some(&shown) && !matches!(step, Step::Scroll(_)) {
                        // Small models repeat the last step instead of saying "done".
                        end = Some(Step::Done);
                        break;
                    }
                    if r.steps.is_empty() {
                        r.first_action = t0.elapsed().as_secs_f64();
                    }
                    self.hud.show(Mode::Acting, title, &shown);
                    self.perform(&step, goal, apps, stop, false, true)?;
                    r.steps.push(shown);
                }
                Ok(())
            })?;
            match end {
                Some(Step::Done) => return Ok("Done".into()),
                Some(Step::Answer(t)) => return Ok(t),
                Some(Step::Look) | None if r.steps.len() == known => {
                    // Nothing to add after acting is this model's other way to say "done", unless
                    // the goal has more parts. Then it gets one more look, and has to decide.
                    let parts = [" and ", " then ", ","].iter().any(|w| goal.contains(w));
                    if known > 0 && (must_act || !parts) {
                        return Ok("Done".into());
                    }
                    if must_act {
                        bail!("I don't know how to do that here");
                    }
                    must_act = true;
                }
                Some(Step::Look) | None => must_act = false,
                Some(_) => unreachable!("only the three endings are stored"),
            }
            if diff(&before, &self.settle(stop)?) < 0.002 {
                unchanged += 1;
                if unchanged >= 2 {
                    bail!("I'm stuck: nothing on the screen is changing");
                }
            } else {
                unchanged = 0;
            }
        }
        bail!("I ran out of tries for that")
    }

    /// Waits until the screen stops changing, at most about a second.
    fn settle(&self, stop: &Stop) -> Result<Vec<u8>> {
        std::thread::sleep(Duration::from_millis(60));
        let end = Instant::now() + Duration::from_millis(1000);
        let mut last = self.thumb()?;
        let mut calm = 0;
        while Instant::now() < end {
            halted(stop)?;
            std::thread::sleep(Duration::from_millis(45));
            let now = self.thumb()?;
            calm = if diff(&last, &now) < 0.01 { calm + 1 } else { 0 };
            last = now;
            if calm >= 2 {
                break;
            }
        }
        Ok(last)
    }

    /// After starting something: waits for a new focused window, then for it to finish drawing.
    fn arrive(&self, before: &Window, stop: &Stop) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end {
            halted(stop)?;
            let w = self.desk().active_window();
            if !w.class.is_empty() && (w.class != before.class || w.title != before.title) {
                self.settle(stop)?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    }

    /// `more` says another step follows, so this one has to take effect first.
    fn perform(&self, s: &Step, goal: &str, apps: &Apps, stop: &Stop, trusted: bool, more: bool) -> Result<()> {
        let desk = self.desk();
        let win = desk.active_window();
        if !trusted && self.cfg.safety.confirm {
            if let Some(q) = risk(s, goal, &win) {
                self.ask(&q, stop)?;
            }
        }
        match s {
            Step::Open(name) => {
                apps.find(name).with_context(|| format!("I can't find an app called {name}"))?.launch()?;
                if more {
                    self.arrive(&win, stop)?;
                }
            }
            Step::Goto(url) => {
                let url = if url.contains("://") { url.clone() } else { format!("https://{url}") };
                // Addresses come from speech and a model; keep them out of the shell.
                std::process::Command::new("xdg-open")
                    .arg(&url)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(|mut c| std::thread::spawn(move || c.wait()))
                    .context("could not run xdg-open")?;
                if more {
                    self.arrive(&win, stop)?;
                }
            }
            Step::Mouse(g, what) => {
                self.point(what, *g, win, stop)?;
                if more {
                    self.settle(stop)?;
                }
            }
            Step::TypeInto { text, field, enter } => {
                self.point(&format!("Click {}", text_field(field)), Gesture::Click, win.clone(), stop)?;
                std::thread::sleep(Duration::from_millis(40));
                // Replace what the field holds, instead of adding to it. In a document or a
                // terminal that would be destructive.
                if field.contains("field") && !win.is_terminal() && !is_document(&win) {
                    desk.press(&Chord::parse("ctrl+a")?)?;
                }
                desk.type_text(text, &|| stop.load(Ordering::SeqCst)).map_err(|e| halted(stop).err().unwrap_or(e))?;
                if *enter {
                    desk.press(&Chord::parse("enter")?)?;
                }
                if more {
                    self.settle(stop)?;
                }
            }
            Step::Write(t) => desk.type_text(t, &|| stop.load(Ordering::SeqCst)).map_err(|e| halted(stop).err().unwrap_or(e))?,
            Step::Press(k) => {
                desk.press(&Chord::parse(k)?)?;
                if more {
                    self.settle(stop)?;
                }
            }
            Step::Scroll(n) => {
                desk.scroll(*n)?;
                if more {
                    self.settle(stop)?;
                }
            }
            Step::Focus(name) => {
                let id = clean_id(name);
                if !(desk.focus(name)? || (id != *name && desk.focus(&id)?)) {
                    bail!("{name} is not open");
                }
                if more {
                    self.settle(stop)?;
                }
            }
            Step::CloseWindow => desk.close_window()?,
            Step::Desktop(d) => match (&desk.hypr, d) {
                (Some(h), Desktop::Workspace(n)) => h.workspace(n)?,
                (Some(h), Desktop::MoveToWorkspace(n)) => h.move_to_workspace(n)?,
                (Some(h), Desktop::Fullscreen) => h.fullscreen()?,
                (Some(h), Desktop::Float) => h.float()?,
                (None, Desktop::Workspace(n)) if desk.kind == Kind::Kde => kwin(match n.as_str() {
                    "e+1" => "Switch to Next Desktop".into(),
                    "e-1" => "Switch to Previous Desktop".into(),
                    n => format!("Switch to Desktop {n}"),
                })?,
                (None, Desktop::MoveToWorkspace(n)) if desk.kind == Kind::Kde => kwin(format!("Window to Desktop {n}"))?,
                (None, Desktop::Fullscreen) if desk.kind == Kind::Kde => kwin("Window Fullscreen".into())?,
                _ => bail!("this desktop has no command for that"),
            },
            Step::Run(c) => spawn(c)?,
            Step::Answer(_) | Step::Look | Step::Done => {}
        }
        Ok(())
    }

    fn point(&self, what: &str, g: Gesture, window: Window, stop: &Stop) -> Result<()> {
        let mut hands = Hands { e: self, desk: self.desk(), stop, window, put: None };
        hands.put = hands.desk.real_cursor();
        let r = lock(&self.dexter).act(what, g, &mut hands);
        hands.desk.release_all();
        r.map(|_| ()).map_err(|e| {
            if e.downcast_ref::<Halt>().is_some() || !e.to_string().contains("not found") {
                return e;
            }
            let target = what.split_once(' ').map_or(what, |w| w.1);
            anyhow::anyhow!("I can't find {target}")
        })
    }

    /// Asks before something risky. Yes comes from the listen key, a spoken yes, or `sky-crash yes`.
    fn ask(&self, question: &str, stop: &Stop) -> Result<()> {
        let (tx, rx) = channel();
        *lock(&self.asked) = Some(tx.clone());
        let k = &self.cfg.hotkeys;
        self.hud.show(Mode::Confirm, question, &format!("{} to allow · {} to cancel", pretty(&k.listen), pretty(&k.stop)));
        self.voice.say(question);
        let heard = Stop::default();
        let _guard = SetOnDrop(heard.clone());
        if let Some(f) = self.hear_answer.get() {
            f(tx, heard);
        }
        let end = Instant::now() + Duration::from_secs(self.cfg.safety.confirm_timeout_s);
        let yes = loop {
            if stop.load(Ordering::SeqCst) || Instant::now() > end {
                break false;
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(y) => break y,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break false,
            }
        };
        lock(&self.asked).take();
        self.voice.hush();
        if !yes {
            bail!(Halt("Cancelled".into()));
        }
        Ok(())
    }

    pub fn app_count(&self) -> usize {
        self.apps.read().map_or(0, |a| a.len())
    }
}

struct SetOnDrop(Stop);
impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn next(rx: &Receiver<Result<Step>>, stop: &Stop) -> Result<Option<Result<Step>>> {
    loop {
        halted(stop)?;
        match rx.recv_timeout(Duration::from_millis(30)) {
            Ok(s) => return Ok(Some(s)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

fn kwin(shortcut: String) -> Result<()> {
    let bus = zbus::blocking::Connection::session()?;
    bus.call_method(Some("org.kde.kglobalaccel"), "/component/kwin", Some("org.kde.kglobalaccel.Component"), "invokeShortcut", &(shortcut,))?;
    Ok(())
}

fn is_document(w: &Window) -> bool {
    let c = w.class.to_lowercase();
    ["edit", "kate", "kwrite", "writer", "libreoffice", "code", "obsidian", "zed", "emacs", "vim"].iter().any(|k| c.contains(k))
}

/// "field" alone can be taken for a button with the same label. The usual clash is a search box
/// that already holds text, next to its Search button.
fn text_field(f: &str) -> String {
    if reflex::norm(f) == "the \"search\" field" {
        return "the search input box".into();
    }
    match f.strip_suffix(" field") {
        Some(l) if !l.ends_with(" text") => format!("{l} text field"),
        _ => f.to_string(),
    }
}

fn is_question(goal: &str) -> bool {
    let g = reflex::norm(goal);
    ["what", "what's", "how", "who", "when", "where", "which", "why", "is", "are", "does", "did", "read", "tell"]
        .contains(&g.split(' ').next().unwrap_or(""))
}

/// "Files" is Nautilus or Dolphin to the compositor; try the likely window class too.
fn clean_id(name: &str) -> String {
    match name.to_lowercase().as_str() {
        "files" => "nautilus".into(),
        "text editor" => "texteditor".into(),
        "visual studio code" => "code".into(),
        _ => name.split(' ').next().unwrap_or(name).to_string(),
    }
}

pub fn pretty(keys: &str) -> String {
    keys.split('+')
        .map(|k| {
            let k = k.trim().to_lowercase();
            let mut c = k.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn sentence(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// The question to ask before a step that is hard to undo.
fn risk(s: &Step, goal: &str, win: &Window) -> Option<String> {
    static RISKY: OnceLock<Regex> = OnceLock::new();
    let risky = RISKY.get_or_init(|| {
        Regex::new(r"(?i)\b(pay|buy|purchase|order now|place (your )?order|checkout|check out|subscribe|donate|transfer|delete|remove|erase|discard|uninstall|format|reset|wipe|empty trash|send|post|publish|submit|reply|sign out|log ?out|shut ?down|power off|restart|reboot)\b")
            .expect("valid")
    });
    static COMMAND: OnceLock<Regex> = OnceLock::new();
    let command = COMMAND.get_or_init(|| {
        Regex::new(r"(?i)(\brm\s+-|\bmkfs|\bdd\s+(if|of)=|\bsudo\b|\bshutdown\b|\breboot\b|\bpoweroff\b|\bchmod\s+-R|\bchown\s+-R|>\s*/dev/|\|\s*(ba|z)?sh\b)").expect("valid")
    });
    let terminal = win.is_terminal();
    let ask = |what: String| Some(sentence(&format!("{what}?")));
    match s {
        Step::Mouse(g, what) if *g != Gesture::Hover && risky.is_match(what) => ask(s.show()),
        Step::TypeInto { text, enter, .. } if terminal && *enter => ask(format!("run \"{text}\" in the terminal")),
        Step::TypeInto { text, .. } | Step::Write(text) if command.is_match(text) => ask(format!("type \"{text}\"")),
        Step::Write(text) if terminal && text.contains('\n') => ask(format!("run \"{text}\" in the terminal")),
        Step::Press(k) => {
            let c = Chord::parse(k).ok()?;
            // Saying "press enter" yourself is already a yes.
            let said = reflex::norm(goal).contains("enter");
            if c.is_enter() && terminal && !said {
                return ask("press Enter in the terminal".into());
            }
            (c.name == "Delete" && !goal.to_lowercase().contains("delete")).then(|| "Press Delete?".to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risky_steps_ask_first() {
        let term = Window { class: "kitty".into(), ..Window::default() };
        let web = Window { class: "firefox".into(), ..Window::default() };
        let m = |s: &str| Step::Mouse(Gesture::of(s), s.into());
        assert_eq!(risk(&m("Click the \"Pay now\" button"), "", &web).as_deref(), Some("Click the \"Pay now\" button?"));
        assert!(risk(&m("Click the \"Delete\" button"), "delete it", &web).is_some());
        assert!(risk(&m("Click the \"Add to cart\" button"), "", &web).is_none());
        assert!(risk(&m("Click the \"Payments\" tab"), "", &web).is_none());
        assert!(risk(&Step::Press("enter".into()), "list files", &term).is_some());
        assert!(risk(&Step::Press("enter".into()), "press enter", &term).is_none());
        assert!(risk(&Step::Press("enter".into()), "search", &web).is_none());
        assert!(risk(&Step::Write("sudo rm -rf /".into()), "", &web).is_some());
        assert!(risk(&Step::Write("Dear Anna".into()), "", &term).is_none());
    }
}
