//! Runs one command from words to finished.

use crate::agent::{Act, Agent, Turn};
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
    agent: Agent,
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
    /// Said aloud when it worked.
    #[serde(skip)]
    pub say: Option<String>,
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

/// There was nothing to do it to directly, so it has to be done on the screen.
#[derive(Debug)]
struct Elsewhere;
impl std::fmt::Display for Elsewhere {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("nothing is playing that I can control")
    }
}
impl std::error::Error for Elsewhere {}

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
            agent: Agent::new(cfg.agent.clone()),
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
            // Dexter-1 only draws drags now, and needs no head start for those.
            if self.cfg.planner.click {
                return Ok(());
            }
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
                let rest = shortcut.is_none() && reflex::wants_running(goal, &steps);
                let last = steps.len();
                for (i, s) in steps.iter().enumerate() {
                    halted(stop)?;
                    self.hud.show(Mode::Acting, &title, &s.show());
                    // The user's own shortcuts were approved when they wrote them.
                    match self.perform(s, goal, &apps, stop, shortcut.is_some(), rest || i + 1 < last) {
                        Err(e) if last == 1 && e.downcast_ref::<Elsewhere>().is_some() => {
                            // No player answers, so press its button on the screen.
                            let what = format!("Click the \"{}\" button of the player", if matches!(s, Step::Media("Pause")) { "Pause" } else { "Play" });
                            if !matches!(s, Step::Media("Pause" | "Play")) {
                                return Err(e);
                            }
                            self.point(&what, Gesture::Click, self.desk().active_window(), stop)?;
                            r.steps.push(Step::Mouse(Gesture::Click, what).show());
                            r.say = s.spoken();
                        }
                        done => {
                            done?;
                            r.steps.push(s.show());
                            r.say = s.spoken();
                        }
                    }
                }
                if !rest {
                    return Ok("Done".into());
                }
                return self.press_play(goal, &title, &apps, stop, &mut r);
            }
            r.say = Some("Done".into());
            if is_question(goal) && r.steps.is_empty() {
                return self.pursue(goal, &title, &apps, stop, &mut r, t0);
            }
            if r.steps.is_empty() {
                let (steps, more) = reflex::head(goal, &apps, &self.cfg);
                for s in steps.iter().filter(|_| more) {
                    halted(stop)?;
                    self.hud.show(Mode::Acting, &title, &s.show());
                    self.perform(s, goal, &apps, stop, false, true)?;
                    r.steps.push(s.show());
                }
            }
            if !r.steps.is_empty() && reflex::only_start(goal) {
                return self.press_play(goal, &title, &apps, stop, &mut r);
            }
            // Something was started, or it is plainly a task: see it through on the screen.
            let parts = reflex::parts(goal);
            if (!r.steps.is_empty() || (parts.is_none() && reflex::is_task(goal))) && self.agent.ready() {
                return self.work(goal, &title, &apps, stop, &mut r);
            }
            let Some(parts) = parts.filter(|_| r.steps.is_empty()) else {
                return match self.pursue(goal, &title, &apps, stop, &mut r, t0) {
                    // The planner is stuck; the larger model may still know the way.
                    Err(e) if e.downcast_ref::<Halt>().is_none() && self.agent.ready() => self.work(goal, &title, &apps, stop, &mut r),
                    done => done,
                };
            };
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
                    match done {
                        Err(e) if e.downcast_ref::<Halt>().is_none() && self.agent.ready() => return self.work(goal, &title, &apps, stop, &mut r),
                        done => last = done?,
                    }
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
                match r.say.take() {
                    _ if text != "Done" => self.voice.say(&text),
                    Some(s) => self.voice.say(&s),
                    None if self.voice.mode() == crate::config::SpeechMode::Full => self.voice.say(&text),
                    None => {}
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
        let (mut unchanged, mut must_act, mut first) = (0, false, true);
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
            let answer = first && is_question(goal);
            first = false;
            // The plan streams in on its own thread, so a later step never waits for text
            // that arrived while an earlier one was being carried out.
            std::thread::scope(|scope| -> Result<()> {
                let (tx, rx) = channel::<Result<Step>>();
                let over = Arc::new(AtomicBool::new(false));
                let quit = over.clone();
                let (past, names, jpeg) = (&past, &names, &jpeg);
                scope.spawn(move || {
                    let ask = Ask { goal, window: &window, done: past, apps: names, jpeg, must_act, answer };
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
                // The screen does not answer it yet; now it may go and look for the answer.
                Some(Step::Look) | None if answer && self.agent.ready() => return self.work(goal, title, apps, stop, r),
                Some(Step::Look) | None if answer => continue,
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

    /// Gets a launcher or a web game going, once it has loaded.
    fn press_play(&self, goal: &str, title: &str, apps: &Apps, stop: &Stop, r: &mut Report) -> Result<String> {
        let game = r.steps.last().and_then(|s| s.split_once("%5Cplay+")).map(|s| s.1.trim_end_matches("+online").replace('+', " "));
        match game {
            Some(g) => self.start_web_game(&g, title, stop, r),
            None => self.start_launcher(goal, title, apps, stop, r),
        }
    }

    fn start_launcher(&self, goal: &str, title: &str, apps: &Apps, stop: &Stop, r: &mut Report) -> Result<String> {
        let end = Instant::now() + Duration::from_secs(if self.agent.ready() { 12 } else { 25 });
        while Instant::now() < end {
            halted(stop)?;
            self.hud.show(Mode::Thinking, title, "waiting for its Play button");
            let win = self.desk().active_window();
            let shot = self.shot()?;
            let view = lock(&self.scaler).sharp(&shot, win.rect.as_ref(), 1600)?;
            r.plans += 1;
            if self.planner.sees("a big \"Play\" button", &view.jpeg)? {
                let (x, y) = self.planner.find("Click the \"Play\" button", &view.jpeg)?;
                if self.press_if_play(&shot, view.to_screen(x, y), win, title, stop, r)? {
                    return Ok("Done".into());
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if self.agent.ready() {
            return self.work(goal, title, apps, stop, r);
        }
        bail!("It is open, but I can't see a Play button")
    }

    /// Game sites are full of advertisements that say "Play". Only the larger model can tell them
    /// apart, so without it the last press is left to the user.
    fn start_web_game(&self, game: &str, title: &str, stop: &Stop, r: &mut Report) -> Result<String> {
        let name = crate::apps::clean(game).replace(' ', "");
        // The window's title names the page. Until it does, the old page is showing.
        let here = || crate::apps::clean(&self.desk().active_window().title).replace(' ', "").contains(&name);
        let end = Instant::now() + Duration::from_secs(20);
        self.hud.show(Mode::Thinking, title, "waiting for it to load");
        while !here() {
            halted(stop)?;
            if Instant::now() > end {
                bail!("I opened a page for {game}, but it has not loaded");
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        self.settle(stop)?;
        let open = format!("{} is open", sentence(game));
        if !self.agent.ready() {
            return Ok(open);
        }
        let what = format!("Click the button that starts the {game} game itself. Advertisements that say Play or Start do not count");
        let end = Instant::now() + Duration::from_secs(12);
        loop {
            // The game loads after its page, and advertisements push things around meanwhile.
            std::thread::sleep(Duration::from_millis(700));
            halted(stop)?;
            let win = self.desk().active_window();
            let shot = self.shot()?;
            let view = lock(&self.scaler).sharp(&shot, win.rect.as_ref(), 1280)?;
            r.plans += 1;
            if let Some((x, y)) = self.agent.find(&what, &view.jpeg)? {
                if self.press_if_play(&shot, view.to_screen(x, y), win, title, stop, r)? {
                    break;
                }
            }
            // Many games start on their own board, with nothing to press.
            if Instant::now() > end {
                return Ok(open);
            }
        }
        if !here() {
            self.desk().press(&Chord::parse("alt+left")?)?;
            bail!("That button led somewhere else, so I went back. {open}");
        }
        Ok("Done".into())
    }

    /// Presses a button only when what is there really reads as Play.
    fn press_if_play(&self, shot: &Shot, at: (f64, f64), win: Window, title: &str, stop: &Stop, r: &mut Report) -> Result<bool> {
        let label = self.planner.label(&lock(&self.scaler).closeup(shot, at.0, at.1)?)?;
        let said = crate::apps::clean(&label);
        // "Play now" and longer lines are what advertisements say.
        if !["play", "play game", "play button", "start", "start game", "launch", "launch game", "new game"].contains(&said.as_str()) {
            return Ok(false);
        }
        let shown = format!("click \"{}\"", label.trim_matches(['"', '.']));
        self.hud.show(Mode::Acting, title, &shown);
        self.hand(stop, win, |h| {
            h.glide(at.0, at.1)?;
            h.click(false, 1)
        })?;
        r.steps.push(shown);
        std::thread::sleep(Duration::from_millis(1000));
        self.settle(stop)?;
        Ok(true)
    }

    /// Gives the whole task to the larger model: look, one action, look again.
    fn work(&self, goal: &str, title: &str, apps: &Apps, stop: &Stop, r: &mut Report) -> Result<String> {
        let names = apps.names();
        let mut past: Vec<Turn> = r.steps.iter().map(|s| Turn { reply: format!("<think>First step.</think>\n<action>{}</action>", started(s)), note: String::new() }).collect();
        let mut allowed: Vec<String> = vec![];
        let (mut same, mut last) = (0, None);
        for _ in 0..self.cfg.agent.max_steps {
            halted(stop)?;
            let doing = r.steps.last().cloned().unwrap_or_default();
            self.hud.show(Mode::Thinking, title, &doing);
            let shot = self.shot()?;
            let win = self.desk().active_window();
            let (view, before) = {
                let mut s = lock(&self.scaler);
                (s.sharp(&shot, win.rect.as_ref(), self.cfg.agent.image_width)?, s.thumb(&shot)?)
            };
            r.plans += 1;
            let (thought, act, reply) = self.agent.next(goal, &names, &past, &view.jpeg)?;
            halted(stop)?;
            same = if last.as_ref() == Some(&act) && act != Act::Wait { same + 1 } else { 0 };
            if same >= 3 {
                bail!("I'm stuck: the same step keeps doing nothing");
            }
            last = Some(act.clone());
            let mut shown = describe(&act, &thought);
            self.hud.show(Mode::Acting, title, &shown);
            let mut note = String::new();
            let step = match act {
                Act::Finished(t) => return Ok(if t.trim().is_empty() { "Done".into() } else { t }),
                Act::CallUser(t) => bail!(Halt(t)),
                Act::Wait => {
                    std::thread::sleep(Duration::from_millis(1200));
                    None
                }
                Act::Mouse(g, p) => {
                    let at = view.to_screen(p.0, p.1);
                    if g != Gesture::Hover {
                        let label = lock(&self.scaler).closeup(&shot, at.0, at.1).and_then(|j| self.planner.label(&j));
                        // Judge a click by what is really under it, and by what the model says it is.
                        let what = format!("Click \"{}\"", label.as_deref().unwrap_or(&thought).trim_matches(['"', '.']));
                        let named: String = thought.split('"').skip(1).step_by(2).collect::<Vec<_>>().join(" ");
                        let q = risk(&Step::Mouse(g, what.clone()), goal, &win).or_else(|| risk(&Step::Mouse(g, format!("Click \"{named}\"")), goal, &win));
                        if let Some(q) = q.filter(|q| self.cfg.safety.confirm && !allowed.contains(q)) {
                            self.ask(&q, stop)?;
                            allowed.push(q);
                        }
                        if let Ok(l) = label {
                            shown = format!("click \"{}\"", l.trim_matches(['"', '.']));
                        }
                    }
                    self.hand(stop, win, |h| {
                        h.glide(at.0, at.1)?;
                        match g {
                            Gesture::Hover => Ok(()),
                            Gesture::Double => h.click(false, 2),
                            g => h.click(g == Gesture::Right, 1),
                        }
                    })?;
                    None
                }
                Act::Drag(a, b) => {
                    let (a, b) = (view.to_screen(a.0, a.1), view.to_screen(b.0, b.1));
                    self.hand(stop, win, |h| {
                        h.glide(a.0, a.1)?;
                        h.button(false, true)?;
                        for i in 1..=12 {
                            let k = i as f64 / 12.0;
                            h.glide(a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k)?;
                        }
                        std::thread::sleep(Duration::from_millis(60));
                        h.button(false, false)
                    })?;
                    None
                }
                Act::Scroll(n) => Some(Step::Scroll(n)),
                Act::Type(t) => Some(Step::Write(t)),
                Act::Keys(k) => match Chord::parse(&k) {
                    // Desktop shortcuts are the user's own, and unknown to the model.
                    Ok(c) if c.mods & crate::keys::SUPER == 0 => Some(Step::Press(k)),
                    _ => {
                        note = format!("The keys {k} cannot be pressed here.");
                        None
                    }
                },
                Act::Open(n) => match (apps.find(&n), reflex::parse(&format!("open {n}"), apps, &self.cfg)) {
                    (Some(a), _) => Some(Step::Open(a.name.clone())),
                    (None, Some(s)) if s.len() == 1 => s.into_iter().next(),
                    _ => {
                        note = format!("No app called {n} is installed. Search opens the best website for it.");
                        None
                    }
                },
                Act::Search(q) => Some(Step::Goto(reflex::first_result(&q))),
            };
            if let Some(s) = &step {
                self.perform(s, goal, apps, stop, false, true)?;
            }
            r.steps.push(shown);
            let after = self.settle(stop)?;
            if note.is_empty() && diff(&before, &after) < 0.0005 {
                note = "Nothing on the screen has changed after that.".into();
            }
            past.push(Turn { reply, note });
        }
        bail!("That took too many steps, so I stopped")
    }

    /// Lends out the mouse for a moment, under the same rules as every other click.
    fn hand(&self, stop: &Stop, window: Window, f: impl FnOnce(&mut Hands) -> Result<()>) -> Result<()> {
        let mut hands = Hands { e: self, desk: self.desk(), stop, window, put: None };
        hands.put = hands.desk.real_cursor();
        let r = f(&mut hands);
        hands.desk.release_all();
        r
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
        // Launchers can take their time.
        let end = Instant::now() + Duration::from_secs(15);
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
            // Hyprland gives this no meaning of its own, and models know it from Windows.
            Step::Press(k) if k.eq_ignore_ascii_case("alt+f4") => return self.perform(&Step::CloseWindow, goal, apps, stop, trusted, more),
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
            Step::CloseWindow => match desk.close(None)? {
                Some(true) => {}
                Some(false) => bail!("The window is still open; it may be asking about unsaved work"),
                None => bail!("no window is focused"),
            },
            Step::CloseApp(name) => {
                let mut names = apps.find(name).map(|a| a.window_names()).unwrap_or_default();
                names.push(name.clone());
                match desk.close(Some(&names))? {
                    Some(true) => {}
                    Some(false) => bail!("{name} is still open; it may be asking about unsaved work"),
                    None => bail!("{name} is not open"),
                }
            }
            Step::Media(m) => {
                if !crate::media::control(m)? {
                    bail!(Elsewhere);
                }
            }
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
        // LFM3 is faster and better at finding things, icons above all. Dexter-1 draws drags, and
        // takes over when LFM3 does not answer.
        let r = match self.cfg.planner.click && g != Gesture::Drag {
            true => match self.aim(what, g, &mut hands) {
                Err(e) if e.downcast_ref::<ureq::Error>().is_some() => lock(&self.dexter).act(what, g, &mut hands),
                r => r,
            },
            false => lock(&self.dexter).act(what, g, &mut hands),
        };
        hands.desk.release_all();
        r.map(|_| ()).map_err(|e| {
            if e.downcast_ref::<Halt>().is_some() || !e.to_string().contains("not found") {
                return e;
            }
            let target = what.split_once(' ').map_or(what, |w| w.1);
            anyhow::anyhow!("I can't find {target}")
        })
    }

    fn aim(&self, what: &str, g: Gesture, hands: &mut Hands) -> Result<(f64, f64)> {
        let shot = self.shot()?;
        let view = lock(&self.scaler).sharp(&shot, hands.window.rect.as_ref(), self.cfg.planner.click_width)?;
        let (x, y) = self.planner.find(what, &view.jpeg)?;
        let p = view.to_screen(x, y);
        // Nothing risky was asked for, or it was already agreed to. Make sure a near miss is not either.
        if self.cfg.safety.confirm && g != Gesture::Hover && risk(&Step::Mouse(g, what.into()), "", &hands.window).is_none() {
            let label = lock(&self.scaler).closeup(&shot, p.0, p.1).and_then(|j| self.planner.label(&j)).unwrap_or_default();
            if let Some(q) = risk(&Step::Mouse(g, format!("Click \"{}\"", label.trim_matches(['"', '.']))), "", &hands.window) {
                self.ask(&q, hands.stop)?;
            }
        }
        hands.glide(p.0, p.1)?;
        match g {
            Gesture::Hover => {}
            Gesture::Double => hands.click(false, 2)?,
            g => hands.click(g == Gesture::Right, 1)?,
        }
        Ok(p)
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

/// A step already taken, in the larger model's own words.
fn started(step: &str) -> String {
    let q = |s: &str| s.replace(['\\', '\''], "");
    match step.split_once(' ') {
        Some(("goto", u)) if u.contains("%5C") => format!("Search(query='{}')", q(&u.split("%5C").nth(1).unwrap_or("").replace('+', " "))),
        Some(("open" | "goto", n)) => format!("Open(name='{}')", q(n)),
        _ => "Wait()".into(),
    }
}

/// What the HUD shows for an action.
fn describe(a: &Act, thought: &str) -> String {
    match a {
        Act::Mouse(..) | Act::Drag(..) => thought.chars().take(90).collect(),
        Act::Scroll(n) => Step::Scroll(*n).show(),
        Act::Type(t) => format!("type \"{}\"", t.trim_end()),
        Act::Keys(k) => format!("press {k}"),
        Act::Open(n) => format!("open {n}"),
        Act::Search(q) => format!("look up {q}"),
        Act::Wait => "wait".into(),
        Act::CallUser(t) | Act::Finished(t) => t.clone(),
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
            if c.is_enter() && c.mods & crate::keys::CTRL != 0 && !said {
                return ask("send this".into());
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
