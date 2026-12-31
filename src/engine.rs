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
use crate::maker::{self, Maker};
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
    maker: Maker,
    mind: crate::play::Mind,
    scaler: Mutex<Scaler>,
    apps: RwLock<Apps>,
    /// Where a pending question wants its answer.
    asked: Mutex<Option<Sender<bool>>>,
    /// The last click changed nothing on the screen.
    dull: AtomicBool,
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
            maker: Maker::new(cfg.maker.clone()),
            mind: crate::play::Mind::new(cfg.player.clone()),
            dexter: Mutex::new(Dexter::new(cfg.dexter.clone())),
            scaler: Mutex::new(Scaler::new()),
            apps: RwLock::new(Apps::load()),
            desk: RwLock::new(Arc::new(desk)),
            asked: Mutex::new(None),
            dull: AtomicBool::new(false),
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
        self.dull.store(false, Ordering::SeqCst);
        let title = goal.trim().to_string();
        self.hud.show(Mode::Thinking, &title, "");
        let apps = self.apps.read().unwrap_or_else(|e| e.into_inner());
        let result = (|| -> Result<String> {
            let shortcut = reflex::shortcut(&self.cfg, goal).map(|i| &self.cfg.shortcuts[i]);
            let goal = shortcut.map(|s| s.goal.as_str()).filter(|g| !g.is_empty()).unwrap_or(goal);
            if let Some(job) = crate::play::task(goal).filter(|_| shortcut.is_none()) {
                if crate::craft::in_front(&self.desk().active_window()) {
                    if self.mind.ready() {
                        r.first_action = t0.elapsed().as_secs_f64();
                        return self.play(&job, goal, &title, stop, &mut r);
                    }
                    if crate::craft::parse(goal).is_none() {
                        bail!("The model that plays Minecraft is not running at {}", self.cfg.player.url);
                    }
                }
            }
            if let Some((name, open)) = crate::install::wanted(goal).filter(|_| shortcut.is_none()) {
                return self.install(&name, open, &title, stop, &mut r);
            }
            if let Some(done) = crate::prism::wanted(goal).filter(|_| shortcut.is_none()).map(|w| self.minecraft(w, &title, &apps, stop, &mut r)).transpose()?.flatten() {
                return Ok(done);
            }
            if let Some(m) = crate::craft::parse(goal).filter(|_| shortcut.is_none()) {
                let desk = self.desk();
                if crate::craft::in_front(&desk.active_window()) {
                    r.say = None;
                    self.hud.show(Mode::Acting, &title, "");
                    r.first_action = t0.elapsed().as_secs_f64();
                    let look = || self.shot();
                    let done = crate::craft::Player::new(&desk, stop, &look).play(&m, &mut |s| self.hud.show(Mode::Acting, &title, s));
                    halted(stop)?;
                    let done = done?;
                    r.steps.push(goal.to_string());
                    return Ok(done);
                }
            }
            if shortcut.is_none() && crate::craft::beyond(goal) && !goal.contains(" on ") && crate::craft::in_front(&self.desk().active_window()) {
                bail!("I can't do that in Minecraft. I can get wood, stone and ores that are near, hunt animals and monsters, craft simple things, walk, mine what you look at, go to coordinates, and dig stairs and tunnels");
            }
            let quick = shortcut.and_then(reflex::shortcut_steps).or_else(|| reflex::parse(goal, &apps, &self.cfg));
            if let Some(steps) = quick {
                r.first_action = t0.elapsed().as_secs_f64();
                let rest = shortcut.is_none() && reflex::wants_running(goal, &steps);
                let last = steps.len();
                for (i, s) in steps.iter().enumerate() {
                    halted(stop)?;
                    self.hud.show(Mode::Acting, &title, &s.show());
                    // The user's own shortcuts were approved when they wrote them.
                    match self.perform(s, goal, &apps, stop, shortcut.is_some(), rest || i + 1 < last || matches!(s, Step::Goto(_))) {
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
            if let Some(q) = reflex::web_words(goal) {
                // The web, whatever page is in front. A site is searched when it is named.
                let s = Step::Goto(self.cfg.web.search.replace("{}", &reflex::encode(&q)));
                self.hud.show(Mode::Acting, &title, &format!("search for {q}"));
                r.first_action = t0.elapsed().as_secs_f64();
                self.perform(&s, goal, &apps, stop, false, true)?;
                r.steps.push(s.show());
                r.say = s.spoken();
                if !reflex::is_long(goal) {
                    return Ok("Done".into());
                }
            }
            if let Some(text) = self.create(goal, &title, &apps, stop, &mut r)? {
                return Ok(text);
            }
            if is_question(goal) && r.steps.is_empty() {
                return self.pursue(goal, &title, &apps, stop, &mut r, t0);
            }
            if let Some(name) = reflex::unknown_place(goal) {
                // A page or tab with that name on the screen comes first; otherwise it is a website.
                let jpeg = lock(&self.scaler).planner(&self.shot()?, 1280)?;
                r.plans += 1;
                if !self.planner.sees(&format!("a link, tab or button that says \"{name}\""), &jpeg)? {
                    let s = Step::Goto(reflex::first_result(&name));
                    self.hud.show(Mode::Acting, &title, &format!("open the {name} website"));
                    self.perform(&s, goal, &apps, stop, false, true)?;
                    r.steps.push(s.show());
                    if !reflex::is_long(goal) {
                        return Ok("Done".into());
                    }
                }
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
            // Parts that are all about the screen in front are quicker with the planner, and checked after.
            if (!r.steps.is_empty() || (parts.is_none() && reflex::is_task(goal))) && self.agent.ready() {
                return self.work(goal, &title, &apps, stop, &mut r);
            }
            let Some(parts) = parts.filter(|_| r.steps.is_empty()) else {
                let begun = !r.steps.is_empty();
                return match self.pursue(goal, &title, &apps, stop, &mut r, t0) {
                    Ok(t) if t == "Done" && (begun || reflex::is_long(goal)) => self.confirm_done(goal, &title, &apps, stop, &mut r, t0),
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
            if last == "Done" && parts.len() > 1 {
                return self.confirm_done(goal, &title, &apps, stop, &mut r, t0);
            }
            Ok(last)
        })();
        self.desk().release_all();
        r.seconds = t0.elapsed().as_secs_f64();
        match result {
            Ok(text) => {
                // A click that did nothing is not a job done.
                let clicked = r.steps.last().is_some_and(|s| s.contains("click"));
                let text = if text == "Done" && clicked && self.dull.load(Ordering::SeqCst) {
                    "I clicked it, but nothing on the screen changed".into()
                } else {
                    text
                };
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

    /// Starts an instance in Prism Launcher. None when Prism is not there, or this is about something else.
    fn minecraft(&self, w: crate::prism::Wish, title: &str, apps: &Apps, stop: &Stop, r: &mut Report) -> Result<Option<String>> {
        use crate::prism::{instances, pick, Wish};
        let Some(app) = apps.prism() else { return Ok(None) };
        let all = instances();
        let names = || all.iter().take(4).map(|i| i.name.as_str()).collect::<Vec<_>>().join(", ");
        let one = match &w {
            Wish::Latest if all.is_empty() => {
                app.launch()?;
                return Ok(Some("There is no instance in Prism Launcher yet. I opened it, so you can add one".into()));
            }
            Wish::Latest if all.len() > 1 && all[0].last == 0 => return Ok(Some(format!("Which one? You have {}", names()))),
            Wish::Latest => &all[0],
            Wish::Named { name, sure } => match pick(&all, name) {
                Some(i) => i,
                None if *sure && !all.is_empty() => bail!("I can't find an instance called {name}. You have {}", names()),
                None => return Ok(None),
            },
        };
        r.say = None;
        let game = || {
            let w = self.desk().active_window();
            let (class, name) = (w.class.to_lowercase(), w.title.to_lowercase());
            let browser = ["firefox", "chrom", "brave", "zen", "librewolf", "vivaldi", "edge", "opera"].iter().any(|b| class.contains(b));
            class.contains("minecraft") || (name.starts_with("minecraft") && !browser && !class.contains("prism") && !w.is_terminal())
        };
        // A game that is already in front says nothing about the one started now.
        let before = game();
        if before && w == Wish::Latest {
            return Ok(Some("Minecraft is already running".into()));
        }
        self.hud.show(Mode::Acting, title, &format!("starting {} in Prism Launcher", one.name));
        app.launch_with(&["--launch", &one.id])?;
        r.steps.push(format!("launch {} in Prism Launcher", one.name));
        if before {
            return Ok(Some(format!("I started {} in Prism Launcher, next to the game that is already open", one.name)));
        }
        // Large modpacks take minutes to show a window.
        let end = Instant::now() + Duration::from_secs(120);
        while Instant::now() < end {
            halted(stop)?;
            if game() {
                return Ok(Some(format!("{} is running", one.name)));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(Some(format!("I started {} in Prism Launcher, but its window has not come up yet", one.name)))
    }

    /// The player model takes over the keyboard and the mouse for one job.
    fn play(&self, job: &crate::play::Task, goal: &str, title: &str, stop: &Stop, r: &mut Report) -> Result<String> {
        let desk = self.desk();
        self.hud.show(Mode::Acting, title, "");
        self.hud.on_top(true);
        desk.show_pointer(true);
        let look = || self.shot();
        let done = crate::craft::Player::new(&desk, stop, &look)
            .sensitivity()
            .and_then(|ratio| crate::play::play(&self.mind, &desk, stop, job, ratio, &look, &mut |s| self.hud.show(Mode::Acting, title, s)));
        desk.show_pointer(false);
        self.hud.on_top(false);
        halted(stop)?;
        let p = done?;
        r.steps.push(goal.to_string());
        eprintln!("played {:?}: {} moves in {:.0} s, {:.2} s to think", job.words, p.moves, p.seconds, p.think);
        if p.rested {
            return Ok("I think that is done".into());
        }
        Ok(format!("I played for {:.0} seconds. Say it again to go on", p.seconds))
    }

    fn install(&self, name: &str, open: bool, title: &str, stop: &Stop, r: &mut Report) -> Result<String> {
        r.say = None;
        // It may have been installed a moment ago.
        if let Some(a) = Apps::load().find(name) {
            if open {
                a.launch()?;
                return Ok(format!("{} is already installed; opening it", a.name));
            }
            return Ok(format!("{} is already installed", a.name));
        }
        self.hud.show(Mode::Thinking, title, "looking for the package");
        let Some(p) = crate::install::find(name) else {
            bail!("I can't find a package called {name} in your package sources");
        };
        halted(stop)?;
        let note = if p.note.is_empty() { String::new() } else { format!(" {}.", p.note) };
        self.ask(&format!("Install {} from {}?{note}", p.name, p.from), stop)?;
        self.hud.show(Mode::Acting, title, "installing; type your password in the terminal if it asks");
        r.steps.push(format!("install {} from {}", p.name, p.from));
        crate::install::run(&p, stop)?;
        let fresh = Apps::load();
        let app = fresh.find(name).or_else(|| fresh.find(&p.name));
        match app {
            Some(a) if open => {
                a.launch()?;
                Ok(format!("{} is installed; opening it", a.name))
            }
            _ => Ok(format!("{} is installed", p.name)),
        }
    }

    /// Slides, models, drawings and the like are written, not clicked. None when this is not that.
    fn create(&self, goal: &str, title: &str, apps: &Apps, stop: &Stop, r: &mut Report) -> Result<Option<String>> {
        const PENS: &[&str] = &["kolourpaint", "kolour paint", "pinta", "mypaint", "xournal", "rnote", "tux paint", "excalidraw", "tldraw", "js paint", "jspaint", "paint"];
        let win = self.desk().active_window();
        let old = self.maker.revises(goal, &win.title);
        let Some(mut kind) = old.or_else(|| maker::wanted(goal)) else { return Ok(None) };
        if !self.maker.ready() {
            // Clicking it together would fail slowly.
            if matches!(kind, maker::Kind::Drawing | maker::Kind::Model | maker::Kind::Slides | maker::Kind::Sheet) {
                bail!("The maker model is not running, and I need it for a {}", kind.name());
            }
            return Ok(None);
        }
        let mut sheet = None;
        if kind == maker::Kind::Drawing && old.is_none() {
            // In a paint program it is drawn there, by hand.
            let said = format!(" {} ", reflex::norm(goal));
            let named = PENS.iter().find(|p| ["in ", "on ", "with ", "open ", "using "].iter().any(|w| said.contains(&format!(" {w}{p} "))));
            let is_pen = |w: &Window| {
                let t = format!("{} {}", w.class, w.title).to_lowercase();
                PENS.iter().any(|p| t.contains(p))
            };
            if let Some(app) = named.filter(|_| !is_pen(&win)) {
                let step = if apps.find(app).is_some() { Step::Open(app.to_string()) } else { bail!("I can't find an app called {app}") };
                self.hud.show(Mode::Acting, title, &step.show());
                let program = app.replace(' ', "");
                if ["kolourpaint", "pinta"].contains(&program.as_str()) && maker::has(&program) {
                    std::process::Command::new(&program)
                        .arg(maker::blank(goal)?)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .map(|mut c| std::thread::spawn(move || c.wait()))?;
                    self.arrive(&win, stop)?;
                } else {
                    self.perform(&step, goal, apps, stop, false, true)?;
                }
                r.steps.push(step.show());
            }
            if named.is_some() || is_pen(&win) {
                match self.sheet(stop) {
                    Ok(s) => (kind, sheet) = (maker::Kind::Strokes, Some(s)),
                    // The canvas is in use, and nobody said it has to be this one.
                    Err(e) if named.is_none() && e.downcast_ref::<Halt>().is_none() => {}
                    Err(e) => return Err(e),
                }
            }
        }
        let show = |s: &str| self.hud.show(Mode::Thinking, title, s);
        let made = self.maker.make(goal, kind, old.is_some(), stop, &show).map_err(|e| halted(stop).err().unwrap_or(e))?;
        r.plans += 1;
        if let Some(area) = sheet {
            self.hud.show(Mode::Acting, title, "drawing");
            self.draw(&made.source, area, stop)?;
            r.steps.push("draw it".into());
            self.settle(stop)?;
            if crate::pen::inked(&self.shot()?, area) < 0.002 {
                bail!("I moved the pen, but nothing was drawn. Please choose a pen or brush, then ask me again");
            }
            return Ok(Some("Done".into()));
        }
        let name = made.file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        r.steps.push(format!("save {}", made.file.display()));
        self.hud.show(Mode::Acting, title, &format!("open {name}"));
        let before = self.desk().active_window();
        if !maker::open(&made, goal)? {
            return Ok(Some(format!("I saved {name} in {}, but no app here can open it", made.file.parent().unwrap_or(&made.file).display())));
        }
        r.steps.push(format!("open {name}"));
        let shown = self.arrive(&before, stop)?;
        if let Some(d) = &made.doubt {
            eprintln!("make: still doubtful: {d}");
        }
        if !shown {
            return Ok(Some(format!("I saved {name} in {}, but I don't see its window in front", made.file.parent().unwrap_or(&made.file).display())));
        }
        Ok(Some(match made.doubt {
            Some(_) => format!("Your {} is ready, though I'm not happy with every detail. Tell me what to change", kind.name()),
            None => format!("Your {} is ready: {name}", kind.name()),
        }))
    }

    /// The empty canvas of the paint program in front.
    fn sheet(&self, stop: &Stop) -> Result<[f64; 4]> {
        for _ in 0..3 {
            self.settle(stop)?;
            let shot = self.shot()?;
            let view = lock(&self.scaler).sharp(&shot, self.desk().active_window().rect.as_ref(), self.cfg.planner.click_width)?;
            let (x, y) = self.planner.find("Click the middle of the empty white canvas to draw on", &view.jpeg)?;
            let mid = view.to_screen(0.5, 0.5);
            let found = [view.to_screen(x, y), mid].into_iter().filter_map(|p| crate::pen::sheet(&shot, p)).max_by(|a, b| (a[2] * a[3]).total_cmp(&(b[2] * b[3])));
            if let Some(s) = found {
                return Ok(s);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        bail!("I can't see an empty canvas to draw on")
    }

    /// Draws with the mouse, line by line. Moving the mouse yourself stops it.
    fn draw(&self, svg: &str, area: [f64; 4], stop: &Stop) -> Result<()> {
        let lines = crate::pen::place(&crate::pen::lines(svg)?, area);
        self.hand(stop, self.desk().active_window(), |h| {
            for l in &lines {
                h.glide(l[0].0, l[0].1)?;
                h.button(false, true)?;
                std::thread::sleep(Duration::from_millis(8));
                for (i, p) in l[1..].iter().enumerate() {
                    if i % 16 == 0 {
                        h.check()?;
                    }
                    h.desk.move_to(p.0, p.1)?;
                    h.put = Some(*p);
                    std::thread::sleep(Duration::from_millis(2));
                }
                std::thread::sleep(Duration::from_millis(6));
                h.button(false, false)?;
                std::thread::sleep(Duration::from_millis(6));
            }
            Ok(())
        })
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

    /// The planner calls a task done once its steps are taken. Look whether the screen agrees, and
    /// give it one more try when it does not.
    fn confirm_done(&self, goal: &str, title: &str, apps: &Apps, stop: &Stop, r: &mut Report, t0: Instant) -> Result<String> {
        for again in [false, true] {
            self.settle(stop)?;
            self.hud.show(Mode::Thinking, title, "checking the result");
            let jpeg = lock(&self.scaler).planner(&self.shot()?, 1024)?;
            r.plans += 1;
            if self.agent.ready() {
                let title_now = self.desk().active_window().title;
                return match self.agent.finished(goal, &title_now, &jpeg)? || self.planner.finished(goal, &jpeg)? {
                    true => Ok("Done".into()),
                    false => self.work(goal, title, apps, stop, r),
                };
            }
            if self.planner.finished(goal, &jpeg)? {
                return Ok("Done".into());
            }
            let known = r.steps.len();
            // Clicking again could buy or send something twice; going somewhere again is harmless.
            let harmless = r.steps.iter().all(|s| ["goto ", "open ", "scroll ", "switch "].iter().any(|p| s.starts_with(p)));
            if again || !harmless || self.pursue(goal, title, apps, stop, r, t0)? != "Done" || r.steps.len() == known {
                break;
            }
        }
        Ok("I did the steps, but I can't tell from the screen whether it worked".into())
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
        let mut past: Vec<Turn> = r.steps.iter().map(|s| before_that(s)).collect();
        let mut allowed: Vec<String> = vec![];
        let (mut same, mut last) = (0, None);
        // The title at the last look, and whether "finished" was doubted.
        let (mut seen, mut doubted, mut click) = (None::<String>, false, true);
        let answer = is_question(goal);
        let (mut pressed, mut repeats, mut waits) = (vec![], 0, 0);
        let watch = reflex::ends_with_playing(goal);
        let (mut done, mut strays) = (std::collections::HashMap::<String, u32>::new(), 0);
        // What to search for, and the pages it was already typed on.
        let (query, mut typed) = (reflex::search_words(goal), Vec::<String>::new());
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
            // A new page is where a task ends. Without this look, the model goes on clicking there.
            if !answer && seen.as_ref().is_some_and(|t| *t != win.title) && self.agent.finished(goal, &win.title, &view.jpeg)? {
                return Ok("Done".into());
            }
            // Pressing Play on something that plays would pause it, so ask the player, not the picture.
            if watch && !r.steps.is_empty() && crate::media::plays(&win.title) {
                return Ok("Done".into());
            }
            // Searching was the last thing asked for, and a results page has come up.
            if reflex::ends_with_search(goal) && typed.last().is_some_and(|t| *t != win.title) {
                return Ok("Done".into());
            }
            seen = Some(win.title.clone());
            let (thought, act, reply) = self.agent.next(goal, &win.title, &names, &past, &view.jpeg, click)?;
            click = true;
            halted(stop)?;
            same = if last.as_ref().is_some_and(|l| alike(l, &act)) { same + 1 } else { 0 };
            if same == 1 && !answer && self.agent.finished(goal, &win.title, &view.jpeg)? {
                return Ok("Done".into());
            }
            // The same click again: the page is still on its way, or a text field is waiting for text.
            if same >= 1 && matches!(act, Act::Mouse(..)) {
                std::thread::sleep(Duration::from_millis(1200));
                if diff(&before, &self.settle(stop)?) >= 0.002 {
                    last = None;
                } else {
                    click = false;
                    past.push(Turn { reply, note: "That was already clicked. If it is a text field, use Type on it with the text, ending with \\n to submit it.".into() });
                }
                continue;
            }
            if same >= 3 {
                bail!("I'm stuck: the same step keeps doing nothing");
            }
            last = Some(act.clone());
            if !matches!(act, Act::Wait) {
                waits = 0;
            }
            // Two or three steps taking turns are a loop as well.
            if matches!(act, Act::Keys(_) | Act::Type(_) | Act::Fill(..) | Act::Open(_) | Act::Search(_)) {
                let id = match &act {
                    Act::Fill(_, t) => format!("fill {t}"),
                    a => format!("{a:?}"),
                };
                let n = done.entry(id).or_insert(0);
                *n += 1;
                if *n > 3 {
                    bail!("I'm stuck: I keep repeating the same steps");
                }
            }
            let mut shown = describe(&act, &thought);
            self.hud.show(Mode::Acting, title, &shown);
            let mut note = String::new();
            let aim = match &act {
                Act::Mouse(_, p) | Act::Fill(p, _) => self.closer(&shot, view.to_screen(p.0, p.1), &thought),
                _ => (0.0, 0.0),
            };
            halted(stop)?;
            let step = match act {
                Act::Finished(_) if !answer && !doubted && !self.agent.finished(goal, &win.title, &view.jpeg)? => {
                    doubted = true;
                    past.push(Turn { reply, note: format!("The screen does not show that all of \"{goal}\" is done. Do what is still missing.") });
                    continue;
                }
                Act::Finished(t) => return Ok(if t.trim().is_empty() { "Done".into() } else { t }),
                Act::CallUser(t) => bail!(Halt(t)),
                Act::Wait if waits >= 3 => {
                    if waits >= 6 {
                        bail!("I'm stuck: I waited, but nothing more happened");
                    }
                    waits += 1;
                    // Whatever was typed may have gone nowhere.
                    typed.clear();
                    past.push(Turn { reply, note: "Everything has loaded; waiting longer changes nothing. Take the next step.".into() });
                    continue;
                }
                Act::Wait => {
                    waits += 1;
                    std::thread::sleep(Duration::from_millis(1200));
                    None
                }
                Act::Mouse(..) | Act::Fill(..) if !reflex::about_browser(goal) && toolbar(&win, shot.rect, aim) => {
                    strays += 1;
                    if strays > 3 {
                        bail!("I'm stuck: I can't find what I need on this page");
                    }
                    past.push(Turn { reply, note: "Not clicked: that belongs to the browser itself, not to the page. Its menu, tabs, address bar and extensions are no part of the task. Use what is on the page, or Search to open another website.".into() });
                    continue;
                }
                Act::Mouse(g, _) => {
                    let mut at = aim;
                    if g != Gesture::Hover {
                        let mut label = lock(&self.scaler).closeup(&shot, at.0, at.1).and_then(|j| self.planner.label(&j));
                        // Judge a click by what is really under it, and by what the model says it is.
                        let what = format!("Click \"{}\"", label.as_deref().unwrap_or(&thought).trim_matches(['"', '.']));
                        let named: String = thought.split('"').skip(1).step_by(2).collect::<Vec<_>>().join(" ");
                        let q = risk(&Step::Mouse(g, what.clone()), goal, &win).or_else(|| risk(&Step::Mouse(g, format!("Click \"{named}\"")), goal, &win));
                        let harmless = label.as_deref().is_ok_and(|l| searches(l) || (query.is_some() && submits_search(l, &thought)));
                        if let Some(q) = q.filter(|q| self.cfg.safety.confirm && !harmless && !allowed.contains(q)) {
                            self.ask(&q, stop)?;
                            allowed.push(q);
                        }
                        // Cookie notices usually offer a way to say no right beside "Accept".
                        let consent = label.as_deref().is_ok_and(|l| {
                            let l = crate::apps::clean(l);
                            l.starts_with("accept") || ["allow all", "allow all cookies", "agree to all"].contains(&l.as_str())
                        });
                        if consent && !goal.to_lowercase().contains("accept") {
                            if let Some((p, l)) = self.decline(&shot, &win)? {
                                (at, label) = (p, Ok(l));
                            }
                        }
                        // The same button once more, even with other steps in between, would add or send twice.
                        let name = label.as_deref().map(crate::apps::clean).unwrap_or_default();
                        let twice = pressed.iter().any(|(old, l, q): &(Vec<u8>, String, (f64, f64))| {
                            let same = (q.0 - at.0).abs() < 40.0 && (q.1 - at.1).abs() < 16.0;
                            same && ((counts(l) && counts(&name)) || diff(old, &before) < 0.002)
                        });
                        if twice && !["times", "twice", "again"].iter().any(|w| goal.contains(w)) {
                            if !answer && self.agent.finished(goal, &win.title, &view.jpeg)? {
                                return Ok("Done".into());
                            }
                            repeats += 1;
                            if repeats >= 3 {
                                bail!("I did what I could, but I can't tell from the screen whether it worked");
                            }
                            click = false;
                            past.push(Turn { reply, note: format!("Not pressed: \"{name}\" was already pressed, and that worked. Do what comes next, or use Finished when nothing is left.") });
                            continue;
                        }
                        if !name.is_empty() {
                            let n = done.entry(format!("click {name}")).or_insert(0);
                            *n += 1;
                            if *n > 3 {
                                bail!("I'm stuck: pressing \"{name}\" does not get me further");
                            }
                        }
                        pressed.push((before.clone(), name, at));
                        if let Ok(l) = label {
                            shown = format!("click \"{}\"", l.trim_matches(['"', '.']));
                        }
                    }
                    // The model finds search fields, and then forgets to type. The words are known.
                    let words = query.as_ref().filter(|_| g == Gesture::Click && typed.len() < 3 && typed.iter().all(|t| *t == win.title));
                    let words = words.filter(|_| is_search(&shown, &thought) && !win.is_terminal()).cloned();
                    let title_now = win.title.clone();
                    self.hand(stop, win, |h| {
                        h.glide(at.0, at.1)?;
                        match g {
                            Gesture::Hover => Ok(()),
                            Gesture::Double => h.click(false, 2),
                            g => h.click(g == Gesture::Right, 1),
                        }
                    })?;
                    if let Some(q) = words {
                        std::thread::sleep(Duration::from_millis(500));
                        halted(stop)?;
                        let desk = self.desk();
                        desk.press(&Chord::parse("ctrl+a")?)?;
                        desk.type_text(&q, &|| stop.load(Ordering::SeqCst)).map_err(|e| halted(stop).err().unwrap_or(e))?;
                        std::thread::sleep(Duration::from_millis(200));
                        desk.press(&Chord::parse("enter")?)?;
                        typed.push(title_now);
                        r.steps.push(std::mem::replace(&mut shown, format!("search for \"{q}\"")));
                        note = format!("'{q}' was typed there and submitted.");
                    }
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
                Act::Fill(_, t) => {
                    let at = aim;
                    let send = t.ends_with('\n');
                    let text = t.trim_end().to_string();
                    let field = "the field".to_string();
                    if let Some(q) = risk(&Step::TypeInto { text: text.clone(), field, enter: send }, goal, &win).filter(|q| self.cfg.safety.confirm && !allowed.contains(q)) {
                        self.ask(&q, stop)?;
                        allowed.push(q);
                    }
                    // Emptying is for fields only: in a document or a terminal it would destroy work.
                    let empty = send && !win.is_terminal() && !is_document(&win);
                    self.hand(stop, win, |h| {
                        h.glide(at.0, at.1)?;
                        h.click(false, 1)
                    })?;
                    // Search fields often open into a larger one.
                    std::thread::sleep(Duration::from_millis(250));
                    let desk = self.desk();
                    if empty {
                        desk.press(&Chord::parse("ctrl+a")?)?;
                    }
                    desk.type_text(&text, &|| stop.load(Ordering::SeqCst)).map_err(|e| halted(stop).err().unwrap_or(e))?;
                    if send {
                        std::thread::sleep(Duration::from_millis(150));
                        desk.press(&Chord::parse("enter")?)?;
                    }
                    None
                }
                Act::Keys(k) if same > 0 && k.eq_ignore_ascii_case("ctrl+a") => {
                    note = "It is already selected. Use Type on the field now, with the text that belongs there.".into();
                    None
                }
                Act::Keys(k) if !reflex::about_browser(goal) && ["ctrl+l", "alt+d", "f6", "ctrl+k", "ctrl+t", "ctrl+n"].contains(&k.to_lowercase().as_str()) => {
                    note = "Not pressed: the address bar would replace the page the user has open. Search opens another website in a new tab.".into();
                    None
                }
                Act::Keys(k) => match Chord::parse(&k) {
                    // Desktop shortcuts are the user's own, and unknown to the model.
                    // Closing something is the user's decision.
                    Ok(_) if ["ctrl+w", "ctrl+shift+w", "ctrl+q", "alt+f4"].contains(&k.to_lowercase().as_str()) && !["close", "quit", "exit"].iter().any(|w| goal.to_lowercase().contains(w)) => {
                        note = "Not pressed: nothing may be closed. Go on with the task on this page.".into();
                        None
                    }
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
                // A web search would leave the site the task is about.
                Act::Search(q) if r.steps.first().is_some_and(|s| s.starts_with("goto ")) => {
                    note = format!("Not searched: that would leave this website. Use Type on the search field of this page with '{q}\\n', or go on with what is here.");
                    None
                }
                Act::Search(q) => Some(Step::Goto(reflex::first_result(&q))),
            };
            if let Some(s) = &step {
                self.perform(s, goal, apps, stop, false, true)?;
            }
            r.steps.push(shown);
            let mut after = self.settle(stop)?;
            // Many pages only start to change a moment after the click.
            let end = Instant::now() + Duration::from_millis(1500);
            while diff(&before, &after) < 0.002 && note.is_empty() && Instant::now() < end {
                halted(stop)?;
                std::thread::sleep(Duration::from_millis(120));
                after = self.thumb()?;
                if diff(&before, &after) >= 0.002 {
                    after = self.settle(stop)?;
                }
            }
            if note.is_empty() && diff(&before, &after) < 0.0005 {
                note = "Nothing on the screen has changed after that.".into();
            }
            past.push(Turn { reply, note });
        }
        bail!("That took too many steps, so I stopped")
    }

    /// The button of a cookie notice that refuses, when there is one, and what it says.
    fn decline(&self, shot: &Shot, win: &Window) -> Result<Option<((f64, f64), String)>> {
        let view = lock(&self.scaler).sharp(shot, win.rect.as_ref(), self.cfg.planner.click_width)?;
        let (x, y) = self.planner.find("Click the button that rejects cookies or allows only necessary ones", &view.jpeg)?;
        let at = view.to_screen(x, y);
        let label = self.planner.label(&lock(&self.scaler).closeup(shot, at.0, at.1)?)?;
        let l = label.to_lowercase();
        let no = ["reject", "decline", "necessary", "essential", "refuse", "deny", "disagree", "required only", "do not accept"].iter().any(|w| l.contains(w));
        Ok(no.then_some((at, label)))
    }

    /// Lends out the mouse for a moment, under the same rules as every other click.
    fn hand(&self, stop: &Stop, window: Window, f: impl FnOnce(&mut Hands) -> Result<()>) -> Result<()> {
        let mut hands = Hands { e: self, desk: self.desk(), stop, window, put: None };
        hands.put = hands.desk.real_cursor();
        let r = f(&mut hands);
        hands.desk.release_all();
        r
    }

    /// Looks again from close by before clicking. The first aim is often one small icon off.
    fn closer(&self, shot: &Shot, at: (f64, f64), what: &str) -> (f64, f64) {
        let near = || -> Result<Option<(f64, f64)>> {
            let v = lock(&self.scaler).around(shot, at.0, at.1)?;
            Ok(self.agent.find(what.trim().trim_end_matches('.'), &v.jpeg)?.map(|p| v.to_screen(p.0, p.1)))
        };
        near().ok().flatten().unwrap_or(at)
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

    /// After opening an address: waits until the page is really there.
    fn loaded(&self, before: &Window, url: &str, stop: &Stop) -> Result<()> {
        let host = url.split("://").last().unwrap_or(url).split(['/', '?']).next().unwrap_or(url).trim_start_matches("www.");
        let name = crate::apps::clean(host.rsplit('.').nth(1).unwrap_or(host)).replace(' ', "");
        let (start, mut changed, mut raised) = (Instant::now(), false, false);
        while start.elapsed() < Duration::from_secs(15) {
            halted(stop)?;
            let w = self.desk().active_window();
            changed |= w.title != before.title || w.class != before.class;
            let title = w.title.to_lowercase();
            let page = title.rsplit_once([' ', '\u{a0}']).map_or("", |_| title.split(" — ").next().unwrap_or("").trim());
            // Until a page has a title of its own, the browser shows its name, the address or nothing.
            let blank = !["—", " - "].iter().any(|d| title.contains(d)) || page.is_empty() || page.contains(&format!("{host}/"))
                || ["new tab", "untitled", "loading", "about:blank"].iter().any(|b| page.starts_with(b));
            if changed && !blank {
                if ["problem loading page", "server not found", "this site can’t be reached", "this site can't be reached"].iter().any(|b| title.contains(b)) {
                    bail!("{host} can't be reached");
                }
                if ["human verification", "just a moment", "attention required", "are you a robot", "security check"].iter().any(|b| title.contains(b)) {
                    bail!("{host} wants to check that you are human. Please do that, then ask me again");
                }
                self.settle(stop)?;
                return Ok(());
            }
            // The browser may be on another workspace, and stay there.
            if !changed && !raised && start.elapsed() > Duration::from_millis(1500) {
                raised = true;
                if let Some(b) = default_browser() {
                    self.desk().focus(&b).ok();
                }
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        // It was already open, or it has an unusual title.
        let title = crate::apps::clean(&self.desk().active_window().title).replace(' ', "");
        if changed || title.contains(&name) {
            return Ok(());
        }
        bail!("I opened {host}, but the page has not appeared")
    }

    /// After starting something: waits for a new focused window, then for it to finish drawing.
    fn arrive(&self, before: &Window, stop: &Stop) -> Result<bool> {
        // Launchers can take their time.
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            halted(stop)?;
            let w = self.desk().active_window();
            if !w.class.is_empty() && (w.class != before.class || w.title != before.title) {
                self.settle(stop)?;
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        Ok(false)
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
                    self.loaded(&win, &url, stop)?;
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
            if let Some(q) = risk(&Step::Mouse(g, format!("Click \"{}\"", label.trim_matches(['"', '.']))), "", &hands.window).filter(|_| !searches(&label) && !submits_search(&label, what)) {
                self.ask(&q, hands.stop)?;
            }
        }
        hands.glide(p.0, p.1)?;
        match g {
            Gesture::Hover => {}
            Gesture::Double => hands.click(false, 2)?,
            g => hands.click(g == Gesture::Right, 1)?,
        }
        if g != Gesture::Hover {
            let before = lock(&self.scaler).thumb(&shot)?;
            let end = Instant::now() + Duration::from_millis(1200);
            let mut same = true;
            while same && Instant::now() < end {
                halted(hands.stop)?;
                std::thread::sleep(Duration::from_millis(50));
                same = self.desk().active_window().title == hands.window.title && diff(&before, &self.thumb()?) < 0.0002;
            }
            self.dull.store(same, Ordering::SeqCst);
        }
        Ok(p)
    }

    /// Asks before something risky. Yes comes from the listen key, a spoken yes, or `sky-crash yes`.
    fn ask(&self, question: &str, stop: &Stop) -> Result<()> {
        let (tx, rx) = channel();
        *lock(&self.asked) = Some(tx.clone());
        let k = &self.cfg.hotkeys;
        self.hud.show(Mode::Confirm, question, &format!("{} to allow · {} to cancel", pretty(&k.listen), pretty(&k.stop)));
        eprintln!("asked: {question}");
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

/// The window name of the browser that opens links, such as "firefox".
fn default_browser() -> Option<String> {
    let o = std::process::Command::new("xdg-settings").args(["get", "default-web-browser"]).output().ok()?;
    let s = String::from_utf8_lossy(&o.stdout).trim().trim_end_matches(".desktop").to_lowercase();
    let s = s.rsplit('.').next()?.to_string();
    (!s.is_empty()).then_some(s)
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

/// What the planner already did, as the larger model's own memory.
fn before_that(step: &str) -> Turn {
    let thought: String = match started(step).as_str() {
        "Wait()" => format!("Already done, not to be done again: {}", step.replace(['<', '>'], "")),
        _ => "First step.".into(),
    };
    Turn { reply: format!("<think>{thought}</think>\n<action>{}</action>", started(step)), note: String::new() }
}

/// A search box read back as "submit search" sends nothing to anyone.
fn searches(label: &str) -> bool {
    let l = label.to_lowercase();
    l.contains("search") && !["delete", "remove", "clear", "pay", "buy", "send", "erase"].iter().any(|w| l.contains(w))
}

/// The button of a search box may say no more than "Submit".
fn submits_search(label: &str, aim: &str) -> bool {
    ["submit", "submit button"].contains(&crate::apps::clean(label).as_str()) && aim.to_lowercase().contains("search")
}

/// Whether a click goes to a search field, or to the icon that opens one.
fn is_search(label: &str, thought: &str) -> bool {
    let (l, t) = (label.to_lowercase(), thought.to_lowercase());
    let named = ["search", "looking for", "magnif"].iter().any(|w| l.contains(w)) && !l.contains("result");
    named || ["search bar", "search field", "search box", "search icon", "search input", "search function", "search button"].iter().any(|w| t.contains(w))
}

/// Buttons where a second press does something a second time.
fn counts(label: &str) -> bool {
    label.split(' ').any(|w| ["add", "buy", "order", "send", "submit", "post", "pay", "like", "subscribe", "follow", "delete", "remove", "download", "upvote", "reply"].contains(&w))
}

/// Whether two actions come to the same thing. Clicks a hair apart do.
fn alike(a: &Act, b: &Act) -> bool {
    match (a, b) {
        (Act::Wait, _) => false,
        (Act::Fill(p, t), Act::Fill(q, u)) => t == u && (p.0 - q.0).abs() < 0.03 && (p.1 - q.1).abs() < 0.015,
        (Act::Mouse(g, p), Act::Mouse(h, q)) => g == h && (p.0 - q.0).abs() < 0.03 && (p.1 - q.1).abs() < 0.015,
        _ => a == b,
    }
}

/// What the HUD shows for an action.
fn describe(a: &Act, thought: &str) -> String {
    match a {
        Act::Mouse(..) | Act::Drag(..) => thought.chars().take(90).collect(),
        Act::Scroll(n) => Step::Scroll(*n).show(),
        Act::Type(t) | Act::Fill(_, t) => format!("type \"{}\"", t.trim_end()),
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

/// The top of a browser window: tabs, address, menus and extensions. In full screen there is none.
fn toolbar(w: &Window, screen: crate::desk::Rect, at: (f64, f64)) -> bool {
    let c = w.class.to_lowercase();
    let browser = ["firefox", "chrom", "brave", "librewolf", "vivaldi", "edge", "opera"].iter().any(|b| c.contains(b));
    let Some(r) = w.rect.as_ref().filter(|_| browser) else { return false };
    let full = r.y <= screen.y && r.h >= screen.h;
    !full && at.1 >= r.y && at.1 < r.y + 84.0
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
    fn searching_is_harmless() {
        assert!(searches("Submit the search") && !searches("Submit order") && !searches("Delete search history"));
        assert!(submits_search("Submit", "Click the search input box") && !submits_search("Submit", "Click the \"Send\" button"));
    }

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
