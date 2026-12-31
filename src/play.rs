//! Playing Minecraft by itself: a small game-playing model sees the game and answers with the next
//! 200 ms of keys and mouse, over and over. No mods, no commands, only what a player's hands can do.

use crate::config;
use crate::desk::{Desk, Shot, LEFT, RIGHT};
use crate::engine::Stop;
use crate::frame::Scaler;
use crate::reflex::norm;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The game the model learned from turned this far for one pixel of mouse movement.
const DEGREES: f64 = 0.15;
const STEP: Duration = Duration::from_millis(50);
const STEPS: usize = 4;

const MOBS: &[&str] = &[
    "sheep", "cow", "pig", "chicken", "horse", "donkey", "rabbit", "wolf", "fox", "llama", "cat", "spider", "zombie", "skeleton", "creeper", "slime",
    "enderman", "witch", "pillager", "drowned", "husk", "stray", "phantom", "squid", "cod", "salmon", "villager", "silverfish", "mooshroom", "goat",
];

/// Things named one way by people and another by the game.
#[rustfmt::skip]
const BLOCKS: &[(&[&str], &str)] = &[
    (&["wood", "log", "tree", "oak", "oak wood", "oak log", "oak tree"], "Mine the oak log."),
    (&["birch", "birch wood", "birch log", "birch tree"], "Mine the birch log from the tree."),
    (&["spruce", "spruce wood", "spruce log", "spruce tree"], "Mine the spruce log from the tree."),
    (&["coal", "coal ore"], "Mine the coal ore underground."),
    (&["iron", "iron ore", "raw iron"], "Mine the iron ore underground."),
    (&["gold", "gold ore", "raw gold"], "Mine the gold ore underground."),
    (&["copper", "copper ore", "raw copper"], "Mine the copper ore underground."),
    (&["diamond", "diamond ore"], "Mine the diamond ore underground."),
    (&["redstone", "redstone ore"], "Mine the redstone ore underground."),
    (&["lapis", "lapis ore", "lapis lazuli"], "Mine the lapis ore underground."),
    (&["stone", "cobblestone", "cobble"], "Mine cobblestone underground."),
    (&["dirt"], "Mine dirt from the ground."),
    (&["grass", "seed", "wheat seed"], "Gather grass on the ground."),
    (&["sand"], "Mine sand from the ground."),
    (&["gravel"], "Mine gravel from the ground."),
    (&["flower", "poppy", "dandelion"], "Gather a flower on the ground."),
    (&["sugar cane", "sugarcane"], "Mine the sugar cane."),
    (&["obsidian"], "Mine the obsidian."),
    (&["wool"], "Hunt a sheep."),
    (&["leather", "beef"], "Hunt a cow."),
    (&["pork", "porkchop"], "Hunt a pig."),
    (&["mutton"], "Hunt a sheep."),
];

const CRAFTS: &[&str] = &[
    "pickaxe", "axe", "sword", "shovel", "hoe", "table", "plank", "stick", "torch", "chest", "furnace", "slab", "stair", "bed", "boat", "door", "ladder",
    "bucket", "shield", "bread", "bow", "arrow", "helmet", "chestplate", "legging", "boot", "fence", "campfire", "paper", "book",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    /// In the words the model was trained with.
    pub words: String,
    /// How long the user asked for.
    pub seconds: Option<f64>,
}

fn single(w: &str) -> String {
    let irregular = [("wolves", "wolf"), ("endermen", "enderman"), ("witches", "witch"), ("torches", "torch"), ("foxes", "fox"), ("leaves", "leaf"), ("bookshelves", "bookshelf")];
    if let Some(i) = irregular.iter().find(|i| w.ends_with(i.0)) {
        return format!("{}{}", &w[..w.len() - i.0.len()], i.1);
    }
    let whole = ["glass", "grass", "lapis"].iter().any(|k| w.ends_with(k));
    if whole { w.into() } else { w.strip_suffix('s').unwrap_or(w).into() }
}

fn a(thing: &str) -> String {
    format!("{} {thing}", if thing.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" })
}

/// A job for the player, or None when it is something else. Only asked while Minecraft is in front.
pub fn task(said: &str) -> Option<Task> {
    static RE: OnceLock<[Regex; 5]> = OnceLock::new();
    let [time, get, kill, craft, open] = RE.get_or_init(|| {
        [
            r" for (?:about )?(\d+|an?|one|two|three|four|five|ten) (seconds?|minutes?)$",
            r"^(?:get|collect|gather|find|mine|chop down|chop|cut down|harvest|dig up)(?: me| us)? (.+)$",
            r"^(?:kill|hunt|fight|attack|slay)(?: down)? (.+)$",
            r"^(craft|make|smelt|cook)(?: me| us)? (.+)$",
            r"^(?:open|use)(?: up)? (?:the|a|that) (crafting table|furnace|smoker|blast furnace|chest)$",
        ]
        .map(|r| Regex::new(r).expect("valid"))
    });
    let mut s = norm(said);
    for p in ["please ", "go ", "try to ", "and "] {
        s = s.strip_prefix(p).unwrap_or(&s).to_string();
    }
    let mut seconds = None;
    if let Some(c) = time.captures(&s) {
        let n = match &c[1] {
            "a" | "an" | "one" => 1.0,
            "two" => 2.0,
            "three" => 3.0,
            "four" => 4.0,
            "five" => 5.0,
            "ten" => 10.0,
            d => d.parse().ok()?,
        };
        seconds = Some(n * if c[2].starts_with('m') { 60.0 } else { 1.0 });
        s.truncate(c.get(0)?.start());
    }
    // "Mine this" is about the block in view, which needs no model.
    let thing = |t: &str| -> Option<String> {
        let mut w: Vec<&str> = t.split(' ').collect();
        while w.first().is_some_and(|x| matches!(*x, "a" | "an" | "the" | "some" | "any" | "more" | "of" | "few" | "nearest" | "one") || x.parse::<u32>().is_ok()) {
            w.remove(0);
        }
        if w.is_empty() || w.len() > 4 || w.iter().any(|x| matches!(*x, "this" | "that" | "it" | "down" | "to" | "tunnel" | "block" | "blocks")) {
            return None;
        }
        Some(single(&w.join(" ")))
    };
    let words = if let Some(c) = open.captures(&s) {
        if &c[1] == "crafting table" { "Open the crafting table.".into() } else { format!("Open the {} interface.", &c[1]) }
    } else if let Some(c) = kill.captures(&s) {
        let t = thing(&c[1])?;
        MOBS.contains(&t.split(' ').next_back()?).then(|| format!("Hunt {}.", a(&t)))?
    } else if let Some(c) = craft.captures(&s) {
        let t = thing(&c[2])?;
        if matches!(&c[1], "smelt" | "cook") {
            format!("Smelt {}.", a(&t))
        } else {
            CRAFTS.contains(&t.split(' ').next_back()?).then(|| format!("Craft {}.", a(&t)))?
        }
    } else {
        let t = thing(&get.captures(&s)?[1])?;
        match BLOCKS.iter().find(|b| b.0.contains(&t.as_str())) {
            Some(b) => b.1.into(),
            // "Find a pig", "get an iron pickaxe".
            None if MOBS.contains(&t.as_str()) => format!("Hunt {}.", a(&t)),
            None if CRAFTS.contains(&t.split(' ').next_back()?) => format!("Craft {}.", a(&t)),
            None => return None,
        }
    };
    Some(Task { words, seconds })
}

/// One answer of the model.
#[derive(Debug, Clone, Default, PartialEq)]
struct Chunk {
    dx: f64,
    dy: f64,
    wheel: i32,
    keys: Vec<Vec<Hold>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hold {
    Key(u32),
    Button(u32),
}

fn hold(name: &str) -> Option<Hold> {
    const DIGITS: [&str; 9] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
    if let Some(i) = DIGITS.iter().position(|d| *d == name) {
        return Some(Hold::Key(i as u32 + 2));
    }
    Some(match name {
        "W" => Hold::Key(17),
        "A" => Hold::Key(30),
        "S" => Hold::Key(31),
        "D" => Hold::Key(32),
        "E" => Hold::Key(18),
        "Space" => Hold::Key(57),
        "Shift" => Hold::Key(42),
        "Ctrl" => Hold::Key(29),
        "LB" => Hold::Button(LEFT),
        "RB" => Hold::Button(RIGHT),
        // Everything else stays untouched. That includes Q, which would throw the user's things away.
        _ => return None,
    })
}

/// "<|action_start|>-119 -48 0 ; W ; W ; W Space ; W<|action_end|>"
fn chunk(text: &str) -> Option<Chunk> {
    let t = text.split_once("<|action_start|>").map_or(text, |t| t.1);
    let t = t.split("<|").next()?;
    let mut f = t.split(';');
    let n: Vec<i32> = f.next()?.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
    let [dx, dy, wheel] = n[..] else { return None };
    let keys: Vec<Vec<Hold>> = f.map(|g| g.split_whitespace().take(4).filter_map(hold).collect()).collect();
    if keys.len() != STEPS {
        return None;
    }
    Some(Chunk { dx: dx.clamp(-999, 999).into(), dy: dy.clamp(-999, 999).into(), wheel: wheel.clamp(-3, 3), keys })
}

/// The whole answer from its first two steps.
fn early(text: &str) -> Option<Chunk> {
    let at = text.match_indices(';').nth(2)?.0;
    let second = text[..at].rsplit(';').next()?;
    chunk(&format!("{};{second};{second}", &text[..at]))
}

pub struct Mind {
    cfg: config::Player,
    http: ureq::Agent,
}

impl Mind {
    pub fn new(cfg: config::Player) -> Self {
        Self { http: crate::net::agent(cfg.timeout_s), cfg }
    }

    pub fn ready(&self) -> bool {
        !self.cfg.url.is_empty() && crate::net::healthy(&self.cfg.url)
    }

    fn next(&self, task: &str, jpeg: &[u8], menu: bool) -> Result<Option<Chunk>> {
        // Word for word what the model was trained on.
        let system = format!(
            "You are an experienced Minecraft PC player, proficient in keyboard and mouse operations. Based on the current game screen, plan the next 200ms of actions, consisting of 4 steps. Each step is spaced 50ms apart.\nYour current task is: {task}"
        );
        let img = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg));
        let body = json!({
            "model": self.cfg.model, "temperature": 0.8, "top_p": 0.99, "max_tokens": 48, "cache_prompt": true, "stream": true,
            "stop": ["<|action_end|>", "<|im_end|>"], "chat_template_kwargs": {"enable_thinking": false},
            "messages": [{"role": "system", "content": system}, {"role": "user", "content": [{"type": "image_url", "image_url": {"url": img}}]}],
        });
        let url = format!("{}/chat/completions", self.cfg.url.trim_end_matches('/'));
        let mut r = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .send(body.to_string().as_bytes())
            .with_context(|| format!("the Minecraft player model is not reachable at {}", self.cfg.url))?;
        if !r.status().is_success() {
            let text = r.body_mut().read_to_string().unwrap_or_default();
            bail!("player model error {}: {}", r.status(), text.chars().take(200).collect::<String>());
        }
        let mut text = String::new();
        for line in BufReader::new(r.body_mut().as_reader()).lines() {
            let line = line?;
            let Some(d) = line.strip_prefix("data: ").filter(|d| *d != "[DONE]") else { continue };
            let v: Value = serde_json::from_str(d)?;
            text += v["choices"][0]["delta"]["content"].as_str().unwrap_or("");
            // Outside menus the last two steps always repeat the second, so there is no need to wait for them.
            if !menu {
                if let Some(c) = early(&text) {
                    return Ok(Some(c));
                }
            }
        }
        Ok(chunk(&text))
    }
}

/// Lets go of everything at the end, whatever happens.
struct Hands<'a> {
    desk: &'a Desk,
    down: Vec<Hold>,
}

impl Hands<'_> {
    fn set(&self, h: Hold, down: bool) -> Result<()> {
        match h {
            Hold::Key(k) => self.desk.key(k, down),
            Hold::Button(b) => self.desk.button(b, down),
        }
    }
    fn only(&mut self, want: &[Hold]) -> Result<()> {
        for h in std::mem::take(&mut self.down) {
            if want.contains(&h) {
                self.down.push(h);
            } else {
                self.set(h, false)?;
            }
        }
        for h in want {
            if !self.down.contains(h) {
                self.down.push(*h);
                self.set(*h, true)?;
            }
        }
        Ok(())
    }
}

impl Drop for Hands<'_> {
    fn drop(&mut self) {
        for h in std::mem::take(&mut self.down) {
            self.set(h, false).ok();
        }
        self.desk.release_all();
    }
}

pub struct Played {
    pub seconds: f64,
    /// Median time for one answer.
    pub think: f64,
    pub moves: usize,
    /// It stopped by itself, with nothing left to do.
    pub rested: bool,
}

/// Plays until the time is over or someone says stop. `ratio` is how far the view turns, in degrees,
/// for one unit of mouse movement; None when a menu is open, where the game does not say.
#[allow(clippy::too_many_arguments)]
pub fn play(mind: &Mind, desk: &Desk, stop: &Stop, task: &Task, ratio: Option<f64>, look: &dyn Fn() -> Result<Shot>, on: &mut dyn FnMut(&str)) -> Result<Played> {
    let start = Instant::now();
    let limit = task.seconds.unwrap_or(mind.cfg.seconds).clamp(1.0, 1800.0);
    let mut scaler = Scaler::new();
    let mut hands = Hands { desk, down: vec![] };
    let mut times = vec![];
    let (mut odd, mut idle, mut busy, mut menu) = (0, 0, false, ratio.is_none());
    let mut rested = false;
    while start.elapsed().as_secs_f64() < limit {
        let win = desk.active_window();
        if !crate::craft::in_front(&win) {
            bail!("I stopped, because Minecraft is no longer in front");
        }
        on(&format!("{:.0} of {limit:.0} s", start.elapsed().as_secs_f64()));
        // Let the game show what the last move did. On an older picture the model would make the
        // same correction twice, and miss.
        std::thread::sleep(Duration::from_millis(if menu { 120 } else { 80 }));
        let shot = look()?;
        crate::craft::lava(&shot)?;
        let jpeg = scaler.game(&shot, win.rect.as_ref())?;
        let t = Instant::now();
        let next = mind.next(&task.words, &jpeg, menu)?;
        times.push(t.elapsed().as_secs_f64());
        if stop.load(Ordering::SeqCst) {
            bail!("Stopped");
        }
        let Some(c) = next else {
            odd += 1;
            if odd > 5 {
                bail!("the player model does not answer with moves; is the right model running?");
            }
            hands.only(&[])?;
            continue;
        };
        odd = 0;
        if std::env::var_os("SKY_CRASH_PLAY_TRACE").is_some() {
            eprintln!("move {:.2} {:.2}s menu={menu} at {:?}: {c:?}", start.elapsed().as_secs_f64(), times.last().unwrap_or(&0.0), desk.real_cursor());
        }
        // The model holds still when it has nothing left to do.
        if c.dx == 0.0 && c.dy == 0.0 && c.wheel == 0 && c.keys.iter().all(Vec::is_empty) {
            idle += 1;
            if busy && idle >= 4 {
                rested = true;
                break;
            }
        } else {
            (idle, busy) = (0, true);
        }
        // With a menu open the mouse moves a pointer: one pixel of the model's picture each.
        let k = if menu { win.rect.as_ref().map_or(1.0, |r| r.w / 640.0) } else { DEGREES / ratio.unwrap_or(DEGREES) };
        let before = desk.real_cursor();
        for keys in &c.keys {
            let end = Instant::now() + STEP;
            let n = STEPS as f64;
            if menu {
                // First there, then the click: a step is as long as a slot is wide.
                if c.dx != 0.0 || c.dy != 0.0 {
                    desk.nudge(c.dx * k / n, c.dy * k / n)?;
                    std::thread::sleep(Duration::from_millis(12));
                }
                hands.only(keys)?;
            } else {
                hands.only(keys)?;
                for _ in 0..4 {
                    if c.dx != 0.0 || c.dy != 0.0 {
                        desk.nudge(c.dx * k / n / 4.0, c.dy * k / n / 4.0)?;
                    }
                    std::thread::sleep((STEP / 4).min(end.saturating_duration_since(Instant::now())));
                }
            }
            std::thread::sleep(end.saturating_duration_since(Instant::now()));
            if stop.load(Ordering::SeqCst) {
                bail!("Stopped");
            }
        }
        if c.wheel != 0 {
            desk.scroll(-c.wheel)?;
        }
        // The game holds the pointer still while playing; it only moves in a menu.
        if c.dx.abs().max(c.dy.abs()) * k > 4.0 {
            if let (Some(a), Some(b)) = (before, desk.real_cursor()) {
                menu = (a.0 - b.0).hypot(a.1 - b.1) > 1.5;
            }
        }
        // While thinking, keep digging or eating: letting go would start it again from the beginning.
        let keep: Vec<Hold> = if menu { vec![] } else { hands.down.iter().copied().filter(|h| matches!(h, Hold::Button(_))).collect() };
        hands.only(&keep)?;
    }
    times.sort_by(f64::total_cmp);
    Ok(Played { seconds: start.elapsed().as_secs_f64(), think: times.get(times.len() / 2).copied().unwrap_or(0.0), moves: times.len(), rested })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_jobs() {
        for (s, w) in [
            ("get wood", "Mine the oak log."),
            ("Go chop down a tree.", "Mine the oak log."),
            ("collect some birch logs", "Mine the birch log from the tree."),
            ("find diamonds", "Mine the diamond ore underground."),
            ("mine 3 iron ore", "Mine the iron ore underground."),
            ("kill a cow", "Hunt a cow."),
            ("fight the zombies", "Hunt a zombie."),
            ("craft an iron pickaxe", "Craft an iron pickaxe."),
            ("make me a crafting table", "Craft a crafting table."),
            ("smelt iron ingots", "Smelt an iron ingot."),
            ("open the crafting table", "Open the crafting table."),
        ] {
            assert_eq!(task(s).map(|t| t.words).as_deref(), Some(w), "{s}");
        }
        assert_eq!(task("get wood for 2 minutes").unwrap().seconds, Some(120.0));
        for s in ["mine this", "chop that tree", "dig down to level 11", "dig a tunnel 30 blocks long", "keep mining", "get spotify", "make a presentation about cows", "kill the terminal", "open firefox", "find my notes", "stop"] {
            assert_eq!(task(s), None, "{s}");
        }
    }

    #[test]
    fn reads_moves() {
        let c = chunk("<|action_start|>-119 48 0 ; W ; W Space ; ; LB<|action_end|>").unwrap();
        assert_eq!((c.dx, c.dy, c.wheel), (-119.0, 48.0, 0));
        assert_eq!(c.keys, vec![vec![Hold::Key(17)], vec![Hold::Key(17), Hold::Key(57)], vec![], vec![Hold::Button(LEFT)]]);
        assert_eq!(early("<|action_start|>5 0 0 ; W LB ; W"), None);
        assert_eq!(early("<|action_start|>5 0 0 ; W LB ; W ;").unwrap().keys, chunk("5 0 0 ; W LB ; W ; W ; W").unwrap().keys);
        // Without the end mark, and with keys that must not be pressed.
        assert_eq!(chunk("<|action_start|>0 0 0 ; Q ; Esc ; ; one").unwrap().keys, vec![vec![], vec![], vec![], vec![Hold::Key(2)]]);
        for bad in ["", "The player mines a log", "1 2 ; ; ; ;", "1 2 3 ; W"] {
            assert_eq!(chunk(bad), None, "{bad}");
        }
    }
}
