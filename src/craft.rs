//! Playing Minecraft with the keyboard and the mouse alone: no mods, no commands. The game says where
//! the player is by F3+C, which copies position and view, so every move is checked and corrected.

use crate::desk::{Desk, Shot, Window, LEFT, RIGHT};
use crate::engine::Stop;
use crate::reflex::norm;
use anyhow::{bail, Result};
use regex::Regex;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const W: u32 = 17;
const A: u32 = 30;
const S: u32 = 31;
const D: u32 = 32;
const Q: u32 = 16;
const E: u32 = 18;
const C: u32 = 46;
const SPACE: u32 = 57;
const SNEAK: u32 = 42;
const F3: u32 = 61;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dir {
    Forward,
    Back,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Move {
    Walk { dir: Dir, blocks: Option<f64>, seconds: Option<f64> },
    /// Degrees, positive to the right.
    Turn(f64),
    /// Degrees, positive downwards; None looks straight ahead.
    Tilt(Option<f64>),
    Jump(u32),
    /// Holds the attack button. None: until told to stop.
    Mine(Option<f64>),
    Hit(u32),
    Use(f64),
    Slot(u32),
    Inventory,
    Drop,
    Goto(f64, f64),
    /// Stairs down to this level.
    Down(i32),
    Tunnel(u32),
    Where,
}

const NUMBERS: &[(&str, u32)] = &[
    ("one", 1), ("two", 2), ("three", 3), ("four", 4), ("five", 5), ("six", 6), ("seven", 7), ("eight", 8), ("nine", 9), ("ten", 10),
    ("eleven", 11), ("twelve", 12), ("thirteen", 13), ("fourteen", 14), ("fifteen", 15), ("sixteen", 16), ("twenty", 20), ("thirty", 30),
    ("forty", 40), ("fifty", 50), ("sixty", 60), ("hundred", 100), ("zero", 0),
];

/// What a sentence means while Minecraft is in front.
pub fn parse(said: &str) -> Option<Move> {
    const N: &str = r"(-?\d+(?:\.\d+)?)";
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| {
        [
            r"^(?:walk|go|move|run|step)(?: (forwards?|ahead|straight|back|backwards?|left|right))?(?: (?:for )?N ?(blocks?|steps?|seconds?|s))?(?: (forwards?|ahead|back|backwards?|left|right))?$",
            r"^(?:turn|look|face) (left|right|around|back)(?: N(?: degrees)?)?$",
            r"^(?:look|face) (?:straight )?(up|down|ahead|straight)(?: N(?: degrees)?)?$",
            r"^jump(?: up)?(?: N(?: times)?)?$",
            r"^(?:(?:hold|keep) )?(?:mine|mining|dig|digging|break|breaking|chop|chopping)(?: (?:this|that|it|the|down|away|a|tree|log|wood|block|stone|ore))*(?: for N seconds?)?$",
            r"^(?:attack|hit|punch)(?: (?:it|that|this))?(?: N times)?$",
            r"^(place|use|eat|drink|open|right click)(?: (?:it|this|that|the|a|block|door|chest|food|item|torch))*$",
            r"^(?:(?:select|switch to|take|use|hold) )?(?:hotbar )?slot N$",
            r"^(?:open|close|show)(?: my| the)? inventory$",
            r"^(?:drop|throw)(?: (?:it|this|that|the|away|item))*$",
            r"^(?:go|walk|run|travel|take me|bring me) to(?: coordinates)?(?: x)? N(?: N)?(?: z)? N$",
            r"^(?:dig|mine|go|stairs|make stairs|dig stairs)(?: a staircase| stairs)? down to(?: level| y| layer|y level)* N$",
            r"^(?:dig|mine|make|build)(?: me)? a(?: N blocks?(?: long)?)? tunnel(?: (?:of|for))?(?: N(?: blocks?)?(?: long)?)?$",
            r"^where am i$|^what are my coordinates$|^(?:tell me )?my coordinates$",
        ]
        .map(|r| Regex::new(&r.replace('N', N)).expect("valid"))
        .into()
    });
    let mut s = norm(said).replace("minus ", "-");
    s = s.split(' ').map(|w| NUMBERS.iter().find(|n| n.0 == w).map_or(w.to_string(), |n| n.1.to_string())).collect::<Vec<_>>().join(" ");
    s = s.replace(" once", " 1 times").replace(" twice", " 2 times");
    let (i, c) = re.iter().enumerate().find_map(|(i, r)| Some((i, r.captures(&s)?)))?;
    let text = |i: usize| c.get(i).map(|m| m.as_str());
    let num = |i: usize| text(i).and_then(|t| t.parse::<f64>().ok());
    Some(match i {
        0 => {
            let word = text(1).or(text(4));
            // "Go" or "run" alone could mean anything.
            if word.is_none() && num(2).is_none() && !s.starts_with("walk") {
                return None;
            }
            let dir = match word.unwrap_or("forward") {
                w if w.starts_with("back") => Dir::Back,
                "left" => Dir::Left,
                "right" => Dir::Right,
                _ => Dir::Forward,
            };
            let n = num(2).filter(|n| *n > 0.0);
            let time = text(3).is_some_and(|u| u.starts_with("sec") || u == "s");
            Move::Walk { dir, blocks: n.filter(|_| !time), seconds: n.filter(|_| time) }
        }
        1 => {
            let n = num(2);
            Move::Turn(match text(1)? {
                "left" => -n.unwrap_or(90.0),
                "right" => n.unwrap_or(90.0),
                _ => 180.0,
            })
        }
        2 => Move::Tilt(match text(1)? {
            "up" => Some(-num(2).unwrap_or(45.0)),
            "down" => Some(num(2).unwrap_or(45.0)),
            _ => None,
        }),
        3 => Move::Jump(num(1).unwrap_or(1.0).clamp(1.0, 50.0) as u32),
        4 => Move::Mine(num(1).or((!s.starts_with("hold") && !s.starts_with("keep")).then_some(6.0))),
        5 => Move::Hit(num(1).unwrap_or(1.0).clamp(1.0, 50.0) as u32),
        6 => Move::Use(if matches!(text(1)?, "eat" | "drink") { 2.0 } else { 0.06 }),
        7 => Move::Slot(num(1).filter(|n| (1.0..=9.0).contains(n))? as u32),
        8 => Move::Inventory,
        9 => Move::Drop,
        10 => Move::Goto(num(1)?, num(3)?),
        11 => Move::Down(num(1)? as i32),
        12 => Move::Tunnel(num(1).or(num(2)).unwrap_or(10.0).clamp(1.0, 200.0) as u32),
        _ => Move::Where,
    })
}

/// Things people ask of a player that cannot be done with keys and coordinates alone.
pub fn beyond(said: &str) -> bool {
    let s = norm(said);
    ["find ", "get ", "collect ", "gather ", "craft ", "kill ", "fight ", "build ", "farm ", "tame ", "beat ", "smelt ", "play "].iter().any(|p| s.starts_with(p))
}

pub fn in_front(w: &Window) -> bool {
    let c = w.class.to_lowercase();
    let t = w.title.to_lowercase();
    !w.is_terminal() && !c.contains("prism") && !c.contains("launcher") && !t.contains("launcher") && c.starts_with("minecraft")
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    /// 0 is south (+z), 90 is west (-x).
    pub yaw: f64,
    pub pitch: f64,
}

/// "/execute in minecraft:overworld run tp @s 1.50 64.00 -3.20 90.00 12.00"
fn spot(copied: &str) -> Option<Spot> {
    let (_, rest) = copied.trim().strip_prefix("/execute in ")?.split_once(" run tp @s ")?;
    let n: Vec<f64> = rest.split(' ').filter_map(|w| w.parse().ok()).collect();
    let [x, y, z, yaw, pitch] = n[..] else { return None };
    Some(Spot { x, y, z, yaw: turn(yaw), pitch })
}

/// The same angle between -180 and 180.
fn turn(a: f64) -> f64 {
    (a + 180.0).rem_euclid(360.0) - 180.0
}

fn paste() -> Option<String> {
    let out = Command::new("timeout").args(["1", "wl-paste", "--no-newline", "--type", "text"]).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn copy(text: &str) {
    if let Ok(mut c) = Command::new("wl-copy").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        if let Some(mut i) = c.stdin.take() {
            i.write_all(text.as_bytes()).ok();
        }
        c.wait().ok();
    }
}

fn clear() {
    Command::new("wl-copy").arg("--clear").stdout(Stdio::null()).stderr(Stdio::null()).status().ok();
}

/// Lava glows orange like little else. This only sees what is in view.
pub fn lava(s: &Shot) -> Result<()> {
    let hot = s.px.chunks_exact(4).step_by(97).filter(|p| p[2] > 190 && (70..170).contains(&p[1]) && p[0] < 60).count();
    if hot * 97 * 100 > s.w * s.h * 6 {
        bail!("I stopped, because I think I see lava");
    }
    Ok(())
}

/// Holds keys and buttons for the game, and lets go of all of them at the end, whatever happens.
pub struct Player<'a> {
    desk: &'a Desk,
    stop: &'a Stop,
    keys: Vec<u32>,
    /// Degrees the view turns for one unit of mouse movement.
    ratio: f64,
    /// The ratio has proved right, so small turns need no check.
    sure: bool,
    pitch: f64,
    /// What the user had copied.
    kept: Option<String>,
    copied: bool,
    look: &'a dyn Fn() -> Result<Shot>,
}

impl Drop for Player<'_> {
    fn drop(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            self.desk.key(k, false).ok();
        }
        self.desk.release_all();
        if !self.copied {
            return;
        }
        match self.kept.take() {
            Some(t) if !t.is_empty() => copy(&t),
            _ => clear(),
        }
        // Dozens of positions would push everything else out of the clipboard history.
        if crate::maker::has("cliphist") {
            Command::new("cliphist").args(["delete-query", "/execute in minecraft:"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|mut c| std::thread::spawn(move || c.wait())).ok();
        }
    }
}

impl<'a> Player<'a> {
    pub fn new(desk: &'a Desk, stop: &'a Stop, look: &'a dyn Fn() -> Result<Shot>) -> Self {
        Self { desk, stop, keys: vec![], ratio: 0.15, sure: false, pitch: 0.0, kept: None, copied: false, look }
    }

    /// Sleeps, but notices "stop" and another window coming to the front.
    fn wait(&self, s: f64) -> Result<()> {
        let end = Instant::now() + Duration::from_secs_f64(s);
        loop {
            if self.stop.load(Ordering::SeqCst) {
                bail!("Stopped");
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    fn still_there(&self) -> Result<()> {
        if !in_front(&self.desk.active_window()) {
            bail!("I stopped, because Minecraft is no longer in front");
        }
        Ok(())
    }

    fn key(&mut self, k: u32, down: bool) -> Result<()> {
        if down == self.keys.contains(&k) {
            return Ok(());
        }
        self.keys.retain(|x| *x != k);
        if down {
            self.keys.push(k);
        }
        self.desk.key(k, down)
    }

    fn tap(&mut self, k: u32, s: f64) -> Result<()> {
        self.key(k, true)?;
        let r = self.wait(s);
        self.key(k, false)?;
        r
    }

    /// Where the player is and looks, or None when the game does not say.
    fn spot(&mut self) -> Result<Option<Spot>> {
        self.still_there()?;
        if self.kept.is_none() {
            self.kept = Some(paste().unwrap_or_default());
        }
        clear();
        self.copied = true;
        // Let go at once: Minecraft crashes itself on purpose when F3+C is held for ten seconds.
        self.key(F3, true)?;
        std::thread::sleep(Duration::from_millis(60));
        self.key(C, true)?;
        std::thread::sleep(Duration::from_millis(60));
        self.key(C, false)?;
        self.key(F3, false)?;
        for _ in 0..12 {
            self.wait(0.04)?;
            if let Some(s) = paste().as_deref().and_then(spot) {
                self.pitch = s.pitch;
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    fn must(&mut self) -> Result<Spot> {
        match self.spot()? {
            Some(s) => Ok(s),
            None => bail!("The game did not tell me where you are. Close any menu, and check that wl-clipboard is installed and that F3+C shows a message in the game"),
        }
    }

    fn swing(&self, dx: f64, dy: f64) -> Result<()> {
        // Many small movements, as from a hand; one big jump can get lost.
        let n = (dx.abs().max(dy.abs()) / 40.0).ceil().max(1.0);
        for _ in 0..n as u32 {
            self.desk.nudge(dx / n, dy / n)?;
            self.wait(0.008)?;
        }
        self.wait(0.05)
    }

    /// Turns until the view is right, learning the mouse sensitivity on the way.
    fn face(&mut self, yaw: Option<f64>, pitch: Option<f64>) -> Result<Spot> {
        let mut at = self.must()?;
        let mut dead = 0;
        for _ in 0..7 {
            let dy = yaw.map_or(0.0, |y| turn(y - at.yaw));
            let dp = pitch.map_or(0.0, |p| p.clamp(-89.0, 89.0) - at.pitch);
            if dy.abs() < 1.0 && dp.abs() < 1.5 {
                self.sure = true;
                return Ok(at);
            }
            // At most a third of a circle at once, so that the answer is never ambiguous.
            let step = dy.clamp(-120.0, 120.0);
            self.swing(step / self.ratio, dp / self.ratio)?;
            let now = self.must()?;
            let (asked, did) = if step.abs() > dp.abs() { (step, turn(now.yaw - at.yaw)) } else { (dp, now.pitch - at.pitch) };
            if did.abs() < 0.2 && asked.abs() > 3.0 {
                // The mouse may be set very slow, or a menu may have it.
                dead += 1;
                if dead > 2 {
                    break;
                }
                self.ratio = (self.ratio / 3.0).max(0.005);
            } else if asked.abs() > 3.0 && did * asked > 0.0 {
                self.ratio = (self.ratio * did / asked).clamp(0.005, 3.0);
            }
            at = now;
        }
        let off = yaw.map_or(0.0, |y| turn(y - at.yaw).abs()).max(pitch.map_or(0.0, |p| (p.clamp(-89.0, 89.0) - at.pitch).abs()));
        if off > 6.0 {
            bail!("I can't turn the view. Is a menu open?");
        }
        Ok(at)
    }

    /// Looks up or down without asking the game again, once the mouse is known well.
    fn tilt(&mut self, yaw: f64, pitch: f64) -> Result<()> {
        if !self.sure {
            return self.face(Some(yaw), Some(pitch)).map(|_| ());
        }
        self.swing(0.0, (pitch - self.pitch) / self.ratio)?;
        self.pitch = pitch;
        Ok(())
    }

    fn careful(&self) -> Result<()> {
        lava(&(self.look)()?)
    }

    /// How far the view turns for one unit of mouse movement. None when the game does not say, as
    /// with a menu open.
    pub fn sensitivity(&mut self) -> Result<Option<f64>> {
        let Some(at) = self.spot()? else { return Ok(None) };
        self.swing(60.0, 0.0)?;
        let Some(now) = self.spot()? else { return Ok(None) };
        self.swing(-60.0, 0.0)?;
        let r = turn(now.yaw - at.yaw) / 60.0;
        Ok((0.004..2.0).contains(&r).then_some(r))
    }

    /// Walks towards a point; true when it was reached, false when something is in the way.
    fn walk_to(&mut self, x: f64, z: f64, near: f64, on: &mut dyn FnMut(&str)) -> Result<Spot> {
        let mut at = self.must()?;
        let (mut stuck, mut best) = (0, f64::MAX);
        loop {
            let (dx, dz) = (x - at.x, z - at.z);
            let far = dx.hypot(dz);
            on(&format!("{far:.0} blocks to go"));
            if far <= near {
                self.key(W, false)?;
                return Ok(at);
            }
            if far < best - 0.4 {
                (stuck, best) = (0, far);
            } else {
                stuck += 1;
            }
            if stuck > 14 {
                bail!("I'm stuck {far:.0} blocks away; something is in the way");
            }
            let yaw = turn(-dx.atan2(dz).to_degrees());
            let off = turn(yaw - at.yaw);
            if off.abs() > 25.0 {
                self.key(W, false)?;
                at = self.face(Some(yaw), Some(15.0))?;
            } else if off.abs() > 1.5 {
                self.swing(off / self.ratio, 0.0)?;
            }
            self.careful()?;
            let long = if far > 6.0 { 0.7 } else { (far / 4.3).clamp(0.08, 0.7) };
            if stuck > 5 {
                // Round it, first on one side and then on the other.
                let side = if stuck / 4 % 2 == 1 { D } else { A };
                self.key(side, true)?;
                self.key(SPACE, true)?;
                self.wait(0.9)?;
                self.key(side, false)?;
            }
            self.key(W, true)?;
            // Jumping gets over a block, and keeps the head above water.
            self.key(SPACE, stuck > 0)?;
            self.wait(long)?;
            self.key(SPACE, false)?;
            if far <= 6.0 {
                self.key(W, false)?;
                self.wait(0.12)?;
            }
            let now = self.must()?;
            if now.y < at.y - 12.0 || (now.x - at.x).hypot(now.z - at.z) > 40.0 {
                bail!("I stopped, because you fell or were moved");
            }
            at = now;
        }
    }

    /// To the middle of the block, slowly: on an edge, the block beside holds the player up.
    fn centre(&mut self, yaw: f64) -> Result<Spot> {
        let r = yaw.to_radians();
        let (fx, fz) = (-r.sin().round(), r.cos().round());
        for _ in 0..12 {
            let at = self.must()?;
            let (dx, dz) = (at.x.floor() + 0.5 - at.x, at.z.floor() + 0.5 - at.z);
            let (ahead, right) = (dx * fx + dz * fz, -dx * fz + dz * fx);
            if ahead.abs() < 0.16 && right.abs() < 0.16 {
                return Ok(at);
            }
            let (k, far) = if right.abs() > ahead.abs() { (if right > 0.0 { D } else { A }, right) } else { (if ahead > 0.0 { W } else { S }, ahead) };
            self.key(SNEAK, true)?;
            self.wait(0.06)?;
            self.tap(k, (far.abs() / 1.3).clamp(0.05, 0.4))?;
            self.wait(0.1)?;
            self.key(SNEAK, false)?;
            self.wait(0.05)?;
        }
        self.must()
    }

    /// Digs one block further, straight on or one step down, and goes there.
    fn dig(&mut self, yaw: f64, down: bool, time: &mut f64) -> Result<Spot> {
        self.face(Some(yaw), None)?;
        let from = self.centre(yaw)?;
        let r = yaw.to_radians();
        let (dx, dz) = (-r.sin().round(), r.cos().round());
        let (x, z) = (from.x.floor() + 0.5 + dx, from.z.floor() + 0.5 + dz);
        let floor = from.y - f64::from(u8::from(down));
        // Head, feet, and for stairs the block below.
        let aims: &[f64] = if down { &[8.0, 45.0, 60.0] } else { &[8.0, 45.0] };
        for _ in 0..6 {
            for p in aims {
                self.tilt(yaw, *p)?;
                self.careful()?;
                self.desk.button(LEFT, true)?;
                let w = self.wait(*time);
                self.desk.button(LEFT, false)?;
                w?;
            }
            self.careful()?;
            // Sneaking would not go down a step, so walk, in short steps.
            for _ in 0..7 {
                let at = self.must()?;
                let left = (x - at.x) * dx + (z - at.z) * dz;
                if left < 0.2 {
                    if at.y < floor - 2.5 {
                        bail!("I stopped, because you fell into a cave");
                    }
                    if (at.y - floor).abs() < 0.6 {
                        return Ok(at);
                    }
                    let at = self.centre(yaw)?;
                    self.wait(0.3)?;
                    if (at.y - floor).abs() < 0.6 || (self.must()?.y - floor).abs() < 0.6 {
                        return Ok(at);
                    }
                    // Still up here: the block below is not gone yet.
                    self.tilt(yaw, 85.0)?;
                    self.careful()?;
                    self.desk.button(LEFT, true)?;
                    let w = self.wait(*time);
                    self.desk.button(LEFT, false)?;
                    w?;
                }
                if turn(at.yaw - yaw).abs() > 3.0 {
                    self.face(Some(yaw), None)?;
                }
                self.tap(W, (left / 4.3).clamp(0.06, 0.25))?;
                self.wait(0.15)?;
            }
            // Harder than expected: hold longer, and remember it for the next one.
            *time = (*time * 1.8).min(12.0);
        }
        bail!("I can't get through here. A better tool may help")
    }

    pub fn play(&mut self, m: &Move, on: &mut dyn FnMut(&str)) -> Result<String> {
        self.still_there()?;
        match m {
            Move::Walk { dir, blocks, seconds } => {
                let k = match dir {
                    Dir::Forward => W,
                    Dir::Back => S,
                    Dir::Left => A,
                    Dir::Right => D,
                };
                let Some(n) = *blocks else {
                    self.tap(k, seconds.unwrap_or(1.0).min(120.0))?;
                    return Ok("Done".into());
                };
                let from = self.must()?;
                if *dir == Dir::Forward {
                    let r = from.yaw.to_radians();
                    let at = self.walk_to(from.x - r.sin() * n, from.z + r.cos() * n, 0.6, on)?;
                    return Ok(format!("Walked {:.0} blocks", (at.x - from.x).hypot(at.z - from.z)));
                }
                let (mut gone, mut idle) = (0.0, 0);
                while gone < n - 0.4 && idle < 4 {
                    self.tap(k, ((n - gone) / 4.3).clamp(0.08, 0.8))?;
                    self.wait(0.15)?;
                    let at = self.must()?;
                    let g = (at.x - from.x).hypot(at.z - from.z);
                    idle = if g < gone + 0.1 { idle + 1 } else { 0 };
                    gone = g;
                }
                if gone < n - 0.6 {
                    bail!("I got {gone:.0} blocks far; something is in the way");
                }
                Ok(format!("Walked {gone:.0} blocks"))
            }
            Move::Turn(d) => {
                let at = self.must()?;
                self.face(Some(turn(at.yaw + d)), None)?;
                Ok("Done".into())
            }
            Move::Tilt(p) => {
                self.face(None, Some(p.unwrap_or(0.0)))?;
                Ok("Done".into())
            }
            Move::Jump(n) => {
                for _ in 0..*n {
                    self.tap(SPACE, 0.1)?;
                    self.wait(0.55)?;
                }
                Ok("Done".into())
            }
            Move::Mine(s) => {
                on(if s.is_none() { "mining until you say stop" } else { "mining" });
                self.desk.button(LEFT, true)?;
                let end = Instant::now() + Duration::from_secs_f64(s.unwrap_or(1800.0).min(1800.0));
                while Instant::now() < end {
                    self.wait(0.5)?;
                    self.still_there()?;
                }
                self.desk.button(LEFT, false)?;
                Ok("I stopped mining".into())
            }
            Move::Hit(n) => {
                for _ in 0..*n {
                    self.desk.click(LEFT, 1)?;
                    // A sword needs this long to be at full strength again.
                    self.wait(0.65)?;
                }
                Ok("Done".into())
            }
            Move::Use(s) => {
                self.desk.button(RIGHT, true)?;
                self.wait(*s)?;
                self.desk.button(RIGHT, false)?;
                Ok("Done".into())
            }
            Move::Slot(n) => {
                self.tap(n + 1, 0.05)?;
                Ok("Done".into())
            }
            Move::Inventory => {
                self.tap(E, 0.05)?;
                Ok("Done".into())
            }
            Move::Drop => {
                self.tap(Q, 0.05)?;
                Ok("Done".into())
            }
            Move::Goto(x, z) => {
                let at = self.walk_to(*x, *z, 1.5, on)?;
                Ok(format!("You are at {:.0}, {:.0}", at.x, at.z))
            }
            Move::Down(level) => {
                let mut at = self.must()?;
                if at.y.round() as i32 <= *level {
                    return Ok(format!("You are at level {:.0} already", at.y));
                }
                let yaw = (at.yaw / 90.0).round() * 90.0;
                let mut time = 0.8;
                while at.y.round() as i32 > *level {
                    on(&format!("level {:.0}, going to {level}", at.y));
                    at = self.dig(yaw, true, &mut time)?;
                }
                Ok(format!("You are at level {:.0}", at.y))
            }
            Move::Tunnel(n) => {
                let at = self.must()?;
                let yaw = (at.yaw / 90.0).round() * 90.0;
                let mut time = 0.8;
                for i in 0..*n {
                    on(&format!("{i} of {n} blocks"));
                    self.dig(yaw, false, &mut time)?;
                }
                Ok(format!("The tunnel is {n} blocks long"))
            }
            Move::Where => {
                let at = self.must()?;
                Ok(format!("You are at {:.0}, {:.0}, {:.0}", at.x.floor(), at.y, at.z.floor()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_the_player() {
        let w = |dir, blocks, seconds| Some(Move::Walk { dir, blocks, seconds });
        for (s, m) in [
            ("walk forward 10 blocks", w(Dir::Forward, Some(10.0), None)),
            ("Go back five blocks.", w(Dir::Back, Some(5.0), None)),
            ("walk 3 blocks left", w(Dir::Left, Some(3.0), None)),
            ("walk for 5 seconds", w(Dir::Forward, None, Some(5.0))),
            ("turn around", Some(Move::Turn(180.0))),
            ("turn left", Some(Move::Turn(-90.0))),
            ("look down", Some(Move::Tilt(Some(45.0)))),
            ("jump three times", Some(Move::Jump(3))),
            ("jump twice", Some(Move::Jump(2))),
            ("mine this block", Some(Move::Mine(Some(6.0)))),
            ("chop that tree", Some(Move::Mine(Some(6.0)))),
            ("keep mining", Some(Move::Mine(None))),
            ("open my inventory", Some(Move::Inventory)),
            ("switch to slot 3", Some(Move::Slot(3))),
            ("go to 100, -200", Some(Move::Goto(100.0, -200.0))),
            ("go to 100 64 minus 200", Some(Move::Goto(100.0, -200.0))),
            ("dig down to level 11", Some(Move::Down(11))),
            ("dig down to y minus 58", Some(Move::Down(-58))),
            ("dig a tunnel 30 blocks long", Some(Move::Tunnel(30))),
            ("dig a 20 block tunnel", Some(Move::Tunnel(20))),
            ("where am I?", Some(Move::Where)),
        ] {
            assert_eq!(parse(s), m, "{s}");
        }
        for s in ["go", "go to github", "open firefox", "run the tests", "search for mine", "find diamonds", "stop"] {
            assert_eq!(parse(s), None, "{s}");
        }
    }

    #[test]
    fn reads_the_position() {
        let s = spot("/execute in minecraft:the_nether run tp @s -1.50 64.00 3.20 270.00 12.50").unwrap();
        assert_eq!(s, Spot { x: -1.5, y: 64.0, z: 3.2, yaw: -90.0, pitch: 12.5 });
        assert_eq!(spot("hello"), None);
    }
}
