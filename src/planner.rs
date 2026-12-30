//! LFM3-Omni as a thin planner: one call returns the next few steps, one per line, and each
//! line is acted on as soon as it arrives.

use crate::config;
use crate::step::Step;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};

const SYSTEM: &str = r#"You plan steps on a Linux desktop. From the goal, the window and the screenshot, write the few steps that reach the goal, one per line.

Steps:
open NAME - start an app
goto ADDRESS - go to a website such as example.org; links, pages and folders on the screen are clicked instead
click the "LABEL" button - also link, tab, icon, field, item, menu; when several look alike, add where: in the "NAME" card
double-click the "NAME" icon - opens a file or folder
right-click the "NAME" item
type "TEXT" into the "LABEL" field then enter - fill in a field with words from the goal; leave out "then enter" if it should not be submitted
write "TEXT" - type where the text cursor already is, such as an open document
press KEYS - such as ctrl+s, ctrl+w, alt+f4, enter, escape
scroll down

The last line is one of:
done - the steps above finish the goal
look - more is needed after the screen changes
answer TEXT - reply to a question using what is on the screen

Copy labels exactly as they are written on the screen. Do only what the goal asks. Never repeat a step that was already done."#;

#[rustfmt::skip]
const EXAMPLES: &[(&str, &str, &str, &str)] = &[
    ("search for lamps", "Shop - Firefox", "nothing", "type \"lamps\" into the \"Search\" field then enter\ndone"),
    ("what does the blue mug cost", "Shop - Firefox", "nothing", "answer The blue mug costs $12."),
    ("go to example.org", "Shop - Firefox", "nothing", "goto example.org\ndone"),
    ("open the about page", "Shop - Firefox", "nothing", "click the \"About\" link\ndone"),
    ("put the red lamp in the basket", "Shop - Firefox", "nothing", "click the \"Add\" button in the \"Red lamp\" card\ndone"),
    ("open the calculator", "none", "nothing", "open calculator\ndone"),
    ("show my pictures", "Files", "nothing", "click the \"Pictures\" item in the \"Places\" sidebar\ndone"),
    ("open the music folder and play song one", "Files", "nothing", "double-click the \"Music\" folder\nlook"),
    ("write good morning and save it", "Untitled - Editor", "nothing", "write \"good morning\"\npress ctrl+s\nlook"),
    ("type see you soon in the note", "Untitled - Editor", "nothing", "write \"see you soon\"\ndone"),
    ("buy the blue mug", "Shop - Firefox", "click the \"Blue mug\" link", "click the \"Add to cart\" button\nlook"),
    ("open settings and turn on dark mode", "Settings", "open settings; click the \"Dark\" option", "done"),
];

/// Well-known names that mean a website even without a dot.
#[rustfmt::skip]
const SITES: &[(&str, &str)] = &[
    ("wikipedia", "wikipedia.org"), ("youtube", "youtube.com"), ("github", "github.com"), ("gmail", "mail.google.com"),
    ("google", "google.com"), ("reddit", "reddit.com"), ("amazon", "amazon.com"), ("hacker news", "news.ycombinator.com"),
    ("google maps", "maps.google.com"), ("netflix", "netflix.com"), ("twitter", "x.com"), ("duckduckgo", "duckduckgo.com"),
    ("stack overflow", "stackoverflow.com"), ("chatgpt", "chatgpt.com"), ("claude", "claude.ai"),
];

pub fn site(name: &str) -> Option<&'static str> {
    SITES.iter().find(|s| s.0 == name).map(|s| s.1)
}

/// The planner may only write steps that make sense for this goal, which removes whole classes of
/// mistakes: made-up web addresses, apps that are not installed, stray Enter presses.
///
/// `must_act` removes "look", for when looking again has already brought nothing new.
/// `answer` allows no steps: what is already on the screen usually answers a question.
pub fn grammar(goal: &str, apps: &[String], must_act: bool, answer: bool) -> String {
    if answer {
        return "root ::= \"answer \" [^\\n]{1,240} | \"look\"\n".into();
    }
    let l = goal.to_lowercase();
    let word = |w: &str| l.split(|c: char| !c.is_alphanumeric()).any(|x| x == w);
    let mut steps = vec![
        r#"("click " | "double-click " | "right-click ") tgt"#,
        r#""write " str"#,
        r#""press " key"#,
        r#""scroll " ("down" | "up")"#,
    ];
    let dotted = l.split_whitespace().any(|w| {
        w.trim_matches(|c: char| !c.is_alphanumeric()).split_once('.').is_some_and(|(a, b)| {
            !a.is_empty() && b.len() >= 2 && b.chars().next().is_some_and(char::is_alphabetic)
        })
    });
    if dotted || SITES.iter().any(|s| l.contains(s.0)) || ["website", "site", "web"].iter().any(|w| word(w)) {
        steps.push(r#""goto " url"#);
    }
    if !apps.is_empty() {
        steps.push(r#""open " app"#);
    }
    let submit = ["search", "look", "find", "enter", "submit", "send", "go", "google", "type"].iter().any(|w| word(w));
    steps.push(if submit { r#""type " str " into the " str " field" (" then enter")?"# } else { r#""type " str " into the " str " field""# });
    let apps: Vec<String> = apps.iter().map(|a| Value::String(a.clone()).to_string()).collect();
    format!(
        r#"root ::= (step "\n"){{0,6}} end
end ::= {}"done" | "answer " txt
step ::= {}
app ::= {}
url ::= ("https://")? [a-zA-Z0-9-]{{1,40}} ("." [a-zA-Z0-9-]{{2,30}}){{1,4}} ("/" [a-zA-Z0-9._~:/?#@!$&()*+,;=%-]{{0,160}})?
str ::= "\"" [^"\n]{{1,300}} "\""
tgt ::= "the " str " " kind (" in the " str " " place | " at the " ("top" | "bottom" | "left" | "right"))?
kind ::= "button" | "link" | "tab" | "icon" | "field" | "item" | "menu" | "folder" | "file" | "option" | "checkbox" | "image" | "text"
place ::= "card" | "row" | "panel" | "section" | "sidebar" | "window" | "list" | "menu"
key ::= [a-zA-Z0-9+_]{{1,24}}
txt ::= [^\n]{{1,240}}
"#,
        if must_act { "" } else { "\"look\" | " },
        steps.join(" | "),
        if apps.is_empty() { "\"app\"".to_string() } else { apps.join(" | ") }
    )
}

pub struct Planner {
    cfg: config::Planner,
    http: ureq::Agent,
}

pub struct Ask<'a> {
    pub goal: &'a str,
    pub window: &'a str,
    pub done: &'a [String],
    /// Apps the goal might mean.
    pub apps: &'a [String],
    pub jpeg: &'a [u8],
    pub must_act: bool,
    pub answer: bool,
}

impl Planner {
    pub fn new(cfg: config::Planner) -> Self {
        let http = crate::net::agent(cfg.timeout_s);
        Self { cfg, http }
    }

    fn body(&self, a: &Ask, stream: bool, tokens: u32) -> Value {
        let say = |goal: &str, window: &str, done: &str| format!("Goal: {goal}\nWindow: {window}\nDone so far: {done}");
        let mut m = vec![json!({"role": "system", "content": SYSTEM})];
        for (goal, window, done, reply) in EXAMPLES {
            m.push(json!({"role": "user", "content": say(goal, window, done)}));
            m.push(json!({"role": "assistant", "content": reply}));
        }
        let img = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(a.jpeg));
        let done = if a.done.is_empty() { "nothing".into() } else { a.done.join("; ") };
        let window = if a.window.is_empty() { "none" } else { a.window };
        // The picture comes before the words, so a warmed-up picture stays in the server's cache.
        m.push(json!({"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": img}},
            {"type": "text", "text": say(a.goal, window, &done)}
        ]}));
        let mut b = json!({
            "model": self.cfg.model, "messages": m, "temperature": 0, "max_tokens": tokens,
            "stream": stream, "cache_prompt": true,
        });
        if stream {
            b["grammar"] = grammar(a.goal, a.apps, a.must_act, a.answer).into();
        }
        b
    }

    fn post(&self, body: &Value) -> Result<ureq::http::Response<ureq::Body>> {
        let url = format!("{}/chat/completions", self.cfg.url.trim_end_matches('/'));
        let mut r = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .send(body.to_string().as_bytes())
            .with_context(|| format!("the planner is not reachable at {}", self.cfg.url))?;
        if !r.status().is_success() {
            let text = r.body_mut().read_to_string().unwrap_or_default();
            bail!("planner error {}: {}", r.status(), text.chars().take(200).collect::<String>());
        }
        Ok(r)
    }

    /// Puts the prompt and this picture in the server's cache before the goal is known.
    pub fn warm(&self, jpeg: &[u8]) -> Result<()> {
        let a = Ask { goal: "", window: "", done: &[], apps: &[], jpeg, must_act: false, answer: false };
        self.post(&self.body(&a, false, 1))?.body_mut().read_to_string()?;
        Ok(())
    }

    /// One short answer about a picture.
    fn look(&self, jpeg: &[u8], text: &str, grammar: &str) -> Result<String> {
        let img = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg));
        let body = json!({
            "model": self.cfg.model, "temperature": 0, "max_tokens": 24, "cache_prompt": true, "grammar": grammar,
            "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": img}}, {"type": "text", "text": text}]}],
        });
        let v: Value = serde_json::from_str(&self.post(&body)?.body_mut().read_to_string()?)?;
        Ok(v["choices"][0]["message"]["content"].as_str().unwrap_or("").trim().to_string())
    }

    /// What the thing in the middle of a close-up says.
    pub fn label(&self, jpeg: &[u8]) -> Result<String> {
        self.look(jpeg, "What does the button in the middle say or do? Answer in a few words.", r"root ::= [^\n]{1,60}")
    }

    /// Whether something is on the screen. Reliable for things as plain as a Play button.
    pub fn sees(&self, what: &str, jpeg: &[u8]) -> Result<bool> {
        let ask = format!("Is there {what} on this screen? Answer yes or no.");
        Ok(self.look(jpeg, &ask, r#"root ::= "yes" | "no" | "Yes" | "No""#)?.eq_ignore_ascii_case("yes"))
    }

    /// Where to click for an instruction, as fractions of the picture. It always points somewhere.
    pub fn find(&self, what: &str, jpeg: &[u8]) -> Result<(f64, f64)> {
        let ask = format!(
            "Output the center point of the position corresponding to the following instruction: \n{}. \n\nThe output should just be the coordinates of a point, in the format [x,y].",
            what.trim_end_matches('.')
        );
        let r = self.look(jpeg, &ask, r#"root ::= "[" n "," " "? n "]"
n ::= [0-9] | [1-9] [0-9] | [1-9] [0-9] [0-9] | "1000""#)?;
        let n: Vec<f64> = r.trim_matches(['[', ']']).split(',').filter_map(|x| x.trim().parse().ok()).collect();
        match n[..] {
            [x, y] => Ok((x / 1000.0, y / 1000.0)),
            _ => bail!("the planner sent no position: {r}"),
        }
    }

    /// Streams the plan. `on` gets each step as soon as its line is complete; returning false stops.
    pub fn plan(&self, a: &Ask, stop: &dyn Fn() -> bool, on: &mut dyn FnMut(Step) -> bool) -> Result<()> {
        let r = self.post(&self.body(a, true, 220))?;
        let mut text = String::new();
        let mut on_line = |line: &str| match Step::parse(line) {
            Some(s) => on(fix(s, a.goal)),
            None => true,
        };
        for line in BufReader::new(r.into_body().into_reader()).lines() {
            if stop() {
                return Ok(());
            }
            let line = line.context("the planner's reply was cut off")?;
            let Some(data) = line.strip_prefix("data: ") else { continue };
            if data == "[DONE]" {
                break;
            }
            let v: Value = serde_json::from_str(data)?;
            if let Some(e) = v.get("error") {
                bail!("planner error: {e}");
            }
            text.push_str(v["choices"][0]["delta"]["content"].as_str().unwrap_or(""));
            while let Some((line, rest)) = text.split_once('\n') {
                let (line, rest) = (line.to_string(), rest.to_string());
                text = rest;
                if !on_line(&line) {
                    return Ok(());
                }
            }
        }
        on_line(&text);
        Ok(())
    }
}

/// Corrects two habits of small models.
fn fix(s: Step, goal: &str) -> Step {
    match s {
        Step::TypeInto { text, field, enter } => Step::TypeInto { text: users_words(text, goal), field, enter },
        Step::Mouse(g, what) => Step::Mouse(g, known_place(what, goal)),
        s => s,
    }
}

/// It may copy a nearby word from the screen. When the goal says exactly what to type, the goal wins.
fn users_words(text: String, goal: &str) -> String {
    let l = goal.to_lowercase();
    // Byte offsets only carry over when lowercasing kept the length.
    if l.len() != goal.len() {
        return text;
    }
    let said = ["search for ", "look up "].iter().find_map(|p| l.find(p).map(|i| goal[i + p.len()..].trim()));
    let Some(q) = said.map(|q| q.trim_end_matches(['.', '!', '?'])).filter(|q| !q.is_empty()) else { return text };
    let lq = q.to_lowercase();
    if [" and ", " then ", " in ", " on "].iter().any(|w| lq.contains(w)) || lq.contains(&text.to_lowercase()) {
        return text;
    }
    q.to_string()
}

/// It may invent where a target is, which misleads Dexter-1. A place is kept only when the user
/// named it, as in "add a sourdough to the cart": the button in the "Sourdough" card.
fn known_place(what: String, goal: &str) -> String {
    let Some((head, place)) = what.split_once(" in the \"") else { return what };
    let name = place.split('"').next().unwrap_or("");
    let goal = crate::apps::clean(goal);
    let named = crate::apps::clean(name).split(' ').any(|w| w.len() > 2 && goal.split(' ').any(|g| g == w || g.strip_suffix('s') == Some(w)));
    // The target's own label repeated as its place says nothing.
    let label = crate::apps::clean(head.split('"').nth(1).unwrap_or(""));
    if named && !crate::apps::clean(name).starts_with(&label) { what } else { head.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_follows_the_goal() {
        let g = grammar("open the contact page", &[], false, false);
        assert!(!g.contains("\"goto \" url |") && !g.contains("| \"goto \"") && !g.contains("| \"open \""));
        assert!(grammar("go to example.com", &[], false, false).contains("| \"goto \" url"));
        assert!(grammar("open wikipedia", &["Firefox".into()], false, false).contains("app ::= \"Firefox\""));
        assert!(g.contains("\"look\"") && !grammar("x", &[], true, false).contains("\"look\""));
        assert!(!grammar("that costs 3.50 today", &[], false, false).contains("| \"goto \""));
    }

    #[test]
    fn invented_places_are_dropped() {
        let f = |w: &str, g: &str| known_place(w.into(), g);
        let add = "Click the \"Add to cart\" button in the \"Rye loaf\" card";
        assert_eq!(f(add, "add the rye loaf to the cart"), add);
        assert_eq!(f("Click the \"Contact\" link in the \"Corner Bakery\" menu", "open the contact page"), "Click the \"Contact\" link");
        assert_eq!(f("Click the \"Cart\" button in the \"Cart (3)\" sidebar", "open my cart"), "Click the \"Cart\" button");
    }

    #[test]
    fn the_users_words_win() {
        let s = |t: &str| Step::TypeInto { text: t.into(), field: "f".into(), enter: true };
        assert_eq!(fix(s("Rye loaf"), "search for rye bread"), s("rye bread"));
        assert_eq!(fix(s("rye"), "search for rye and add it"), s("rye"));
        assert_eq!(fix(s("Anna"), "put my name in"), s("Anna"));
    }
}
