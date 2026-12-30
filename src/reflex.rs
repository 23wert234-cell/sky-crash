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
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let re = SPLIT.get_or_init(|| Regex::new(r"(?i),?\s+(?:and then|then|and)\s+|,\s+").expect("valid"));
    let parts: Vec<&str> = re.split(said).collect();
    if !(2..=6).contains(&parts.len()) {
        return None;
    }
    parts.iter().map(|p| one(p, apps, cfg)).collect()
}

/// Splits "open the filters, tick gluten free and apply" into its parts, so the planner gets one
/// thing at a time. None unless every part is clearly an instruction of its own.
pub fn parts(said: &str) -> Option<Vec<String>> {
    const VERBS: &[&str] = &[
        "open", "click", "tick", "untick", "check", "uncheck", "type", "write", "search", "press", "apply", "select", "choose", "pick",
        "add", "remove", "go", "scroll", "save", "close", "send", "turn", "play", "pause", "copy", "paste", "switch", "set", "enable",
        "disable", "submit", "start", "launch", "show", "hide", "expand", "zoom", "refresh", "delete", "put", "drag", "confirm",
    ];
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let re = SPLIT.get_or_init(|| Regex::new(r"(?i),?\s+(?:and then|then|and)\s+|,\s+").expect("valid"));
    let v: Vec<String> = re.split(said.trim().trim_end_matches(['.', '!'])).map(|p| p.trim().to_string()).collect();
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
    (&["mute", "unmute", "mute the sound", "toggle mute"], "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle"),
    (&["pause", "play", "pause the music", "play the music", "pause music", "play music", "resume"], "playerctl play-pause"),
    (&["next song", "next track", "skip", "skip this song", "play the next song"], "playerctl next"),
    (&["previous song", "previous track", "last song"], "playerctl previous"),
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
        "close window" | "close this window" | "close the window" | "close this" | "close it" => return Some(Step::CloseWindow),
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
    if let Some(a) = after(&["open ", "launch ", "start ", "run "]) {
        if let Some(app) = apps.find(a) {
            return Some(Step::Open(app.name.clone()));
        }
        return site(a).map(|u| Step::Goto(u.into()));
    }
    if let Some(w) = after(&["switch to ", "focus on ", "focus ", "show me ", "bring up "]) {
        let w = w.strip_prefix("the ").unwrap_or(w).trim_end_matches(" window");
        return apps.find(w).map(|a| Step::Focus(a.name.clone()));
    }
    mouse(s, raw)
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
