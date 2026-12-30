//! Phrases that need no model: they are understood in microseconds.
//! Anything unclear returns None and goes to the planner.

use crate::apps::Apps;
use crate::config::{Config, Shortcut};
use crate::dexter::Gesture;
use crate::planner::site;
use crate::step::{Desktop, Step};
use regex::Regex;
use std::sync::OnceLock;

/// Lowercase, single spaces, no closing punctuation, no politeness.
pub fn norm(s: &str) -> String {
    let mut s = s.trim().to_lowercase().replace('’', "'").replace(',', " ");
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut t = s.trim_end_matches(['.', '!', '?']);
    loop {
        let before = t;
        for (p, to) in [("open up ", "open "), ("fire up ", "open "), ("boot up ", "open "), ("pull up ", "open "), ("start up ", "start ")] {
            if let Some(rest) = t.strip_prefix(p) {
                return norm(&format!("{to}{rest}"));
            }
        }
        for p in ["please ", "hey ", "ok ", "okay ", "now ", "can you ", "could you ", "computer "] {
            t = t.strip_prefix(p).unwrap_or(t);
        }
        for p in [" please", " now", " for me", " thanks", " thank you"] {
            t = t.strip_suffix(p).unwrap_or(t);
        }
        t = t.trim_end_matches(['.', '!', '?']);
        if t == before {
            return t.to_string();
        }
    }
}

pub fn is_stop(s: &str) -> bool {
    ["stop", "stop it", "stop that", "cancel", "cancel that", "never mind", "nevermind", "abort", "halt", "stop stop", "stop stop stop"]
        .contains(&norm(s).as_str())
}

pub fn is_yes(s: &str) -> bool {
    ["yes", "yes do it", "yeah", "yep", "do it", "go ahead", "confirm", "allow", "allow it", "sure", "yes yes", "proceed", "yes proceed"]
        .contains(&norm(s).as_str())
}

pub fn shortcut(cfg: &Config, said: &str) -> Option<usize> {
    let n = norm(said);
    cfg.shortcuts.iter().position(|s| s.say.iter().any(|p| norm(p) == n))
}

pub fn shortcut_steps(s: &Shortcut) -> Option<Vec<Step>> {
    let step = if !s.run.is_empty() {
        Step::Run(s.run.clone())
    } else if !s.open.is_empty() {
        Step::Open(s.open.clone())
    } else if !s.keys.is_empty() {
        Step::Press(s.keys.clone())
    } else if !s.write.is_empty() {
        Step::Write(s.write.clone())
    } else {
        return None;
    };
    Some(vec![step])
}

/// Steps for a whole command, or None when any part of it needs the planner.
pub fn parse(said: &str, apps: &Apps, cfg: &Config) -> Option<Vec<Step>> {
    let said = said.trim();
    if let Some(s) = one(said, apps, cfg) {
        return Some(vec![s]);
    }
    let parts = split(said);
    if !(2..=6).contains(&parts.len()) {
        return None;
    }
    parts.iter().map(|p| one(p, apps, cfg)).collect()
}

/// Opening it is only the start: a game has to be running before "play tetris" is done.
pub fn wants_running(said: &str, steps: &[Step]) -> bool {
    let n = norm(said);
    match steps {
        [Step::Open(_)] => n.starts_with("play "),
        [Step::Goto(u)] => u.contains("%5C"),
        _ => false,
    }
}

/// What is left after opening something is only to get it going: "open minecraft and launch the game".
pub fn only_start(said: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(launch|start|run|play|open|begin)( (the|my|a))?( (game|it|app|program|new game))?$").expect("valid"));
    split(said).last().is_some_and(|p| re.is_match(&norm(p)))
}

/// The first parts that need no model, and what is left: "open minecraft" | "launch the game".
pub fn head(said: &str, apps: &Apps, cfg: &Config) -> (Vec<Step>, bool) {
    let mut steps = vec![];
    for p in split(said) {
        // Only things that can be done blind. A click belongs to the rest of the task.
        match one(p, apps, cfg) {
            Some(s @ (Step::Open(_) | Step::Goto(_) | Step::Focus(_) | Step::Desktop(_))) => steps.push(s),
            _ => return (steps, true),
        }
    }
    (steps, false)
}

fn split(said: &str) -> Vec<&str> {
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let re = SPLIT.get_or_init(|| Regex::new(r"(?i),?\s+(?:and then|then|and)\s+|,\s+").expect("valid"));
    re.split(said.trim().trim_end_matches(['.', '!'])).map(str::trim).collect()
}

/// Whether this reads like a task of several steps rather than one thing to click.
pub fn is_task(said: &str) -> bool {
    let n = norm(said);
    let first = n.split(' ').next().unwrap_or("");
    let big = ["find", "play", "watch", "book", "order", "join", "install", "download", "set", "create", "make", "write", "send", "launch", "start", "listen", "change", "organize", "compare", "check"];
    big.contains(&first) || split(said).len() > 1 || n.split(' ').count() > 9
}

/// Splits "open the filters, tick gluten free and apply" into its parts, so the planner gets one
/// thing at a time. None unless every part is clearly an instruction of its own.
pub fn parts(said: &str) -> Option<Vec<String>> {
    const VERBS: &[&str] = &[
        "open", "click", "tick", "untick", "check", "uncheck", "type", "write", "search", "press", "apply", "select", "choose", "pick",
        "add", "remove", "go", "scroll", "save", "close", "send", "turn", "play", "pause", "copy", "paste", "switch", "set", "enable",
        "disable", "submit", "start", "launch", "show", "hide", "expand", "zoom", "refresh", "delete", "put", "drag", "confirm",
    ];
    let v: Vec<String> = split(said).into_iter().map(String::from).collect();
    // "it" and friends only make sense together with the part before.
    let alone = |p: &str| {
        let n = norm(p);
        let w: Vec<&str> = n.split(' ').collect();
        VERBS.contains(&w[0]) && !w.iter().any(|w| ["it", "that", "them", "this", "those", "one"].contains(w))
    };
    ((2..=6).contains(&v.len()) && v.iter().all(|p| alone(p))).then_some(v)
}

const KEYS: &[(&[&str], &str)] = &[
    (&["close tab", "close this tab", "close the tab"], "ctrl+w"),
    (&["new tab", "open a new tab", "open new tab"], "ctrl+t"),
    (&["reopen tab", "reopen the tab", "reopen closed tab"], "ctrl+shift+t"),
    (&["next tab"], "ctrl+tab"),
    (&["previous tab", "last tab"], "ctrl+shift+tab"),
    (&["go back", "back"], "alt+left"),
    (&["go forward", "forward"], "alt+right"),
    (&["refresh", "reload", "refresh the page", "reload the page", "refresh page", "reload page"], "f5"),
    (&["undo", "undo that", "undo it"], "ctrl+z"),
    (&["redo", "redo that"], "ctrl+shift+z"),
    (&["copy", "copy that", "copy this", "copy it"], "ctrl+c"),
    (&["paste", "paste it", "paste that", "paste here"], "ctrl+v"),
    (&["cut", "cut that", "cut this"], "ctrl+x"),
    (&["select all", "select everything"], "ctrl+a"),
    (&["save", "save it", "save this", "save the file", "save that"], "ctrl+s"),
    (&["zoom in"], "ctrl+equal"),
    (&["zoom out"], "ctrl+minus"),
    (&["page down"], "pagedown"),
    (&["page up"], "pageup"),
    (&["go to the top", "scroll to the top", "go to top"], "ctrl+home"),
    (&["go to the bottom", "scroll to the bottom", "go to bottom"], "ctrl+end"),
    (&["enter", "press enter", "hit enter", "submit"], "enter"),
    (&["escape", "press escape"], "escape"),
];
const RUN: &[(&[&str], &str)] = &[
    (&["volume up", "turn it up", "louder", "turn up the volume", "turn the volume up"], "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 10%+"),
    (&["volume down", "turn it down", "quieter", "turn down the volume", "turn the volume down"], "wpctl set-volume @DEFAULT_AUDIO_SINK@ 10%-"),
    (&["mute", "unmute", "mute the sound", "toggle mute", "mute the video", "mute this video", "unmute the video", "mute the music"], "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle"),
    (&["lock the screen", "lock screen", "lock my computer", "lock the computer"], "loginctl lock-session"),
];

fn one(raw: &str, apps: &Apps, cfg: &Config) -> Option<Step> {
    let s = norm(raw);
    let s = s.as_str();
    let after = |ps: &[&str]| ps.iter().find_map(|p| s.strip_prefix(p)).map(str::trim).filter(|r| !r.is_empty());
    if let Some(k) = KEYS.iter().find(|k| k.0.contains(&s)) {
        return Some(Step::Press(k.1.into()));
    }
    if let Some(r) = RUN.iter().find(|r| r.0.contains(&s)) {
        return Some(Step::Run(r.1.into()));
    }
    match s {
        "close window" | "close this window" | "close the window" | "close this" | "close it" | "quit" | "quit it" | "exit" => return Some(Step::CloseWindow),
        "fullscreen" | "full screen" | "make it fullscreen" | "exit fullscreen" | "toggle fullscreen" => {
            return Some(Step::Desktop(Desktop::Fullscreen))
        }
        "float" | "float this window" | "float window" | "toggle floating" => return Some(Step::Desktop(Desktop::Float)),
        "scroll" | "scroll down" | "scroll down a bit" => return Some(Step::Scroll(5)),
        "scroll down a lot" | "scroll way down" => return Some(Step::Scroll(20)),
        "scroll up" | "scroll up a bit" => return Some(Step::Scroll(-5)),
        "scroll up a lot" | "scroll way up" => return Some(Step::Scroll(-20)),
        "next workspace" => return Some(Step::Desktop(Desktop::Workspace("e+1".into()))),
        "previous workspace" | "last workspace" => return Some(Step::Desktop(Desktop::Workspace("e-1".into()))),
        _ => {}
    }
    if let Some(m) = media(s) {
        return Some(Step::Media(m));
    }
    if let Some(a) = after(&["close ", "quit ", "exit ", "kill "]) {
        let a = ["the ", "this ", "my ", "out of "].iter().fold(a, |a, p| a.strip_prefix(p).unwrap_or(a));
        if crate::apps::VAGUE.contains(&a) && a != "video" && a != "page" {
            return Some(Step::CloseWindow);
        }
        let a = [" app", " window", " windows", " application", " game"].iter().fold(a, |a, p| a.strip_suffix(p).unwrap_or(a));
        // Parts of a window are for the planner; whole apps are closed directly.
        const PARTS: &[&str] = &[
            "tab", "tabs", "popup", "menu", "dialog", "banner", "panel", "sidebar", "notification", "ad", "cookie", "file", "document",
            "video", "page", "cart", "chat", "box", "message", "up", "everything", "all", "drawer", "overlay", "filters",
        ];
        let w: Vec<&str> = a.split(' ').collect();
        if let Some(app) = apps.find(a) {
            return Some(Step::CloseApp(app.name.clone()));
        }
        return (w.len() <= 3 && !w.iter().any(|w| PARTS.contains(w) || ["and", "then"].contains(w))).then(|| Step::CloseApp(a.into()));
    }
    if let Some(n) = after(&["go to workspace ", "switch to workspace ", "open workspace ", "workspace "]) {
        return number(n).map(|n| Step::Desktop(Desktop::Workspace(n)));
    }
    if let Some(n) = after(&["move this to workspace ", "move window to workspace ", "move this window to workspace ", "move the window to workspace ", "send this to workspace "]) {
        return number(n).map(|n| Step::Desktop(Desktop::MoveToWorkspace(n)));
    }
    if let Some(k) = after(&["press ", "hit "]) {
        let k = k.replace(" and ", "+").replace(" plus ", "+").replace(' ', "+").replace("control", "ctrl");
        return crate::keys::Chord::parse(&k).ok().map(|_| Step::Press(k));
    }
    if let Some(t) = after(&["type ", "write "]) {
        // "type X in the search box", "write an email to Anna" and the like need the planner.
        let hard = [" in the ", " into ", " in ", " and press ", " and hit ", " then ", " and save", " and send", " and enter"];
        let vague = ["a ", "an ", "the ", "my ", "something", "some ", "it", "this", "that", "down "];
        if hard.iter().any(|h| s.contains(h)) || vague.iter().any(|v| t.starts_with(v)) {
            return None;
        }
        // Keep the capitals and punctuation the transcript had.
        let raw = raw.trim();
        let i = raw.to_lowercase().find(t.split(' ').next()?).filter(|_| raw.to_lowercase().len() == raw.len())?;
        return Some(Step::Write(raw[i..].to_string()));
    }
    if let Some(q) = after(&["search the web for ", "google ", "search online for ", "web search for ", "search the internet for "]) {
        return Some(Step::Goto(cfg.web.search.replace("{}", &encode(q))));
    }
    if let Some(p) = after(&["go to ", "open ", "visit ", "navigate to ", "browse to "]) {
        if let Some(u) = address(p) {
            return Some(Step::Goto(u));
        }
    }
    if let Some(a) = after(&["open ", "launch ", "start ", "run ", "play "]) {
        if let Some(app) = apps.find(a).filter(|_| !s.starts_with("play ")) {
            return Some(Step::Open(app.name.clone()));
        }
        if let Some(g) = game(a) {
            // An installed one is better than a website.
            return Some(apps.find(g).map_or_else(|| Step::Goto(first_result(&format!("play {g} online"))), |a| Step::Open(a.name.clone())));
        }
        if s.starts_with("play ") {
            return apps.find(a).filter(|a| a.is_game()).map(|a| Step::Open(a.name.clone()));
        }
        return site(a).map(|u| Step::Goto(u.into()));
    }
    if let Some(w) = after(&["switch to ", "focus on ", "focus ", "show me ", "bring up "]) {
        let w = w.strip_prefix("the ").unwrap_or(w).trim_end_matches(" window");
        return apps.find(w).map(|a| Step::Focus(a.name.clone()));
    }
    mouse(s, raw)
}

/// "Pause this video", "resume the music", "next song", and pressing the button for it.
fn media(s: &str) -> Option<&'static str> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(?:(?:click|press|hit|tap) (?:on )?(?:the )?)?(pause|unpause|resume|play|stop|next|previous|last|skip)(?: (?:the |this |my )?(?:next |previous |last )?(?:video|movie|film|show|episode|music|song|track|podcast|playback|audio))?(?: button)?$")
            .expect("valid")
    });
    let verb = re.captures(s)?.get(1)?.as_str();
    let has = |w: &str| s.split(' ').any(|x| x == w);
    // "Next" alone may be a button on a form, and "skip" one on an ad.
    let named = ["video", "movie", "film", "show", "episode", "music", "song", "track", "podcast", "playback", "audio"].iter().any(|w| has(w));
    Some(match verb {
        _ if named && has("next") => "Next",
        _ if named && (has("previous") || has("last")) => "Previous",
        "skip" if named => "Next",
        "pause" => "Pause",
        "stop" if named => "Pause",
        "play" | "resume" | "unpause" => "Play",
        _ => return None,
    })
}

/// Games people play in a browser, however they put it: "a game of chess", "the tetris game".
fn game(s: &str) -> Option<&str> {
    const GAMES: &[&str] = &[
        "tetris", "chess", "2048", "snake", "minesweeper", "solitaire", "sudoku", "wordle", "pacman", "pac man", "pac-man", "checkers",
        "pong", "breakout", "asteroids", "space invaders", "tic tac toe", "connect four", "flappy bird", "crossy road", "mahjong", "geoguessr",
        "slither.io", "agar.io", "krunker", "crossword", "hangman", "blackjack", "spider solitaire", "bubble shooter", "doodle jump",
    ];
    let s = ["a ", "the ", "some ", "game of ", "me "].iter().fold(s, |s, p| s.strip_prefix(p).unwrap_or(s));
    let s = [" game", " online", " in the browser", " in my browser"].iter().fold(s, |s, p| s.strip_suffix(p).unwrap_or(s));
    GAMES.contains(&s).then_some(s)
}

/// Straight to the first real search result, past the results page and its ads.
pub fn first_result(q: &str) -> String {
    format!("https://duckduckgo.com/?q=%5C{}", encode(q))
}

/// "click on the filters button" becomes `Click the "filters" button`, the form Dexter-1 knows.
fn mouse(s: &str, raw: &str) -> Option<Step> {
    const VERBS: &[(&str, &str)] = &[
        ("double click ", "Double-click"), ("double-click ", "Double-click"), ("right click ", "Right-click"),
        ("right-click ", "Right-click"), ("click ", "Click"), ("tap ", "Click"), ("hover over ", "Hover over"), ("drag ", "Drag"),
    ];
    const KINDS: &[&str] = &[
        "button", "link", "tab", "icon", "field", "item", "menu", "folder", "file", "option", "checkbox", "box", "image", "text", "window", "slider",
    ];
    let (p, verb) = VERBS.iter().find(|v| s.starts_with(v.0))?;
    if [" and ", " then ", " until ", " it", " that", " this"].iter().any(|w| format!("{s} ").contains(&format!("{w} "))) && *verb != "Drag" {
        return None;
    }
    let raw = raw.trim().trim_end_matches(['.', '!']);
    // Take the target from the transcript itself, to keep its capitals.
    let i = raw.to_lowercase().find(p.trim_end()).filter(|_| raw.to_lowercase().len() == raw.len())?;
    let mut t = raw[i + p.trim_end().len()..].trim();
    if *verb == "Drag" {
        return t.to_lowercase().contains(" to ").then(|| Step::Mouse(Gesture::Drag, format!("Drag {t}")));
    }
    for a in ["on ", "over ", "the "] {
        if t.len() > a.len() && t.is_char_boundary(a.len()) && t[..a.len()].eq_ignore_ascii_case(a) {
            t = t[a.len()..].trim();
        }
    }
    if t.is_empty() {
        return None;
    }
    // Leave descriptions and quoted labels as they are: "the first result", "Add in the Rye card".
    let words: Vec<&str> = t.split(' ').collect();
    let described = t.contains('"') || words.len() > 5
        || words[..words.len() - 1].iter().any(|w| ["first", "second", "third", "last", "in", "at", "next", "under", "below", "above", "near", "with"].contains(&w.to_lowercase().as_str()));
    let kind = words.last().filter(|k| words.len() > 1 && KINDS.contains(&k.to_lowercase().as_str()));
    let what = match kind {
        _ if described => format!("the {t}"),
        Some(k) => format!("the \"{}\" {}", words[..words.len() - 1].join(" "), k.to_lowercase()),
        None => format!("\"{t}\""),
    };
    Some(Step::Mouse(Gesture::of(verb), format!("{verb} {what}")))
}

fn number(s: &str) -> Option<String> {
    const W: [&str; 11] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    let s = s.strip_prefix("number ").unwrap_or(s);
    let n = s.parse::<u32>().ok().or_else(|| W.iter().position(|w| *w == s).map(|i| i as u32))?;
    (1..=99).contains(&n).then(|| n.to_string())
}

/// A web address as people say it: "github.com", "example dot org slash news".
fn address(s: &str) -> Option<String> {
    let s = s.strip_prefix("the website ").unwrap_or(s);
    let s = s.replace(" dot ", ".").replace(" slash ", "/");
    if let Some(u) = site(&s) {
        return Some(u.into());
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(https?://)?([a-z0-9-]+\.)+([a-z]{2,24})(:\d+)?(/\S*)?$").expect("valid"));
    let c = re.captures(&s)?;
    // "open notes.txt" is a file, not a site.
    let file = ["txt", "pdf", "md", "png", "jpg", "jpeg", "doc", "docx", "odt", "csv", "zip", "mp3", "mp4", "html", "json", "sh", "py", "rs"];
    (!file.contains(&c.get(3)?.as_str())).then_some(s)
}

pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".into(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::tests::sample;

    fn p(s: &str) -> Option<Vec<String>> {
        parse(s, &sample(), &Config::default()).map(|v| v.iter().map(Step::show).collect())
    }
    fn is(s: &str, want: &str) {
        assert_eq!(p(s).map(|v| v.join(" | ")).as_deref(), Some(want), "{s}");
    }

    #[test]
    fn instant_phrases() {
        is("Open Firefox.", "open Firefox");
        is("Please open the terminal", "open kitty");
        is("Open Firefox and go to github.com.", "open Firefox | goto github.com");
        is("go to example dot org slash news", "goto example.org/news");
        is("Search the web for salt & pepper", "goto https://duckduckgo.com/?q=salt+%26+pepper");
        is("Close this tab.", "press ctrl+w");
        is("press control shift t", "press ctrl+shift+t");
        is("Switch to workspace three", "workspace 3");
        is("switch to Firefox", "switch to Firefox");
        is("scroll down", "scroll down");
        is("Type Hello World.", "write \"Hello World.\"");
        is("open wikipedia", "goto wikipedia.org");
    }

    #[test]
    fn media_apps_and_games() {
        for s in ["Pause this video.", "pause the video", "Click pause", "press the pause button", "stop the music", "pause"] {
            is(s, "pause the media");
        }
        is("resume the video", "play the media");
        is("play the next song", "next the media");
        is("skip this song", "next the media");
        is("Close Firefox.", "close Firefox");
        is("quit the terminal", "close kitty");
        is("close the app", "close window");
        is("exit the game", "close window");
        is("close spotify", "close spotify");
        is("open up firefox", "open Firefox");
        is("Open up Tetris.", "goto https://duckduckgo.com/?q=%5Cplay+tetris+online");
        is("play a game of chess", "goto https://duckduckgo.com/?q=%5Cplay+chess+online");
        for s in ["close the popup", "close the cookie banner", "skip", "play despacito on youtube", "launch the game", "open the game"] {
            assert_eq!(p(s), None, "{s}");
        }
    }

    #[test]
    fn tasks_start_with_what_is_certain() {
        let (a, c) = (sample(), Config::default());
        let (steps, more) = head("open firefox and find me a cheap flight", &a, &c);
        assert_eq!((steps, more), (vec![Step::Open("Firefox".into())], true));
        assert_eq!(head("click Save and close it", &a, &c), (vec![], true));
        assert!(wants_running("open tetris", &parse("open tetris", &a, &c).unwrap()));
        assert!(!wants_running("open firefox", &parse("open firefox", &a, &c).unwrap()));
        assert!(only_start("open minecraft and launch the game") && !only_start("open minecraft and join my server"));
        assert!(is_task("find a video about canoes") && !is_task("click the red button"));
    }

    #[test]
    fn clicks_use_the_trained_form() {
        is("Click on the Filters button.", "click the \"Filters\" button");
        is("click Sign in", "click \"Sign in\"");
        is("Double-click the Music folder", "double-click the \"Music\" folder");
        is("right click the first result", "right-click the first result");
        is("drag the Candle card to the red column", "drag the Candle card to the red column");
    }

    #[test]
    fn unclear_goals_go_to_the_planner() {
        for s in [
            "search for salt and pepper", "open my downloads", "write an email to Anna", "type hello in the search box",
            "type hello and press enter now and leave", "how much is the baguette", "click it", "open notes.txt", "",
            "open firefox and find me a cheap flight", "go to the breads page", "press the red button", "start the download",
        ] {
            assert_eq!(p(s), None, "{s}");
        }
    }

    #[test]
    fn long_goals_split_into_parts() {
        assert_eq!(parts("Open the filters, tick gluten free and apply.").unwrap(), ["Open the filters", "tick gluten free", "apply"]);
        for s in ["search for salt and pepper", "find the cheapest and add it to the cart", "open the menu", "write to Anna, Ben and Cleo"] {
            assert_eq!(parts(s), None, "{s}");
        }
    }

    #[test]
    fn stop_and_yes_are_strict() {
        assert!(is_stop("Stop!") && is_stop("Never mind.") && !is_stop("stop the music"));
        assert!(is_yes("Yes, please.") && is_yes("Go ahead") && !is_yes("yes but not that one") && !is_yes("no"));
    }
}
