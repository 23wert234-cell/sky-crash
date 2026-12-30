//! Makes things that nobody wants clicked together: slides, documents, spreadsheets, 3D models,
//! drawings, web pages. A coding model writes a script, the script runs in a sandbox, and the model
//! repairs it until it works. For 3D models it also looks at the result.

use crate::config;
use crate::engine::Stop;
use crate::reflex::norm;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Slides,
    Document,
    Sheet,
    /// A Blender scene.
    Model,
    Drawing,
    /// Lines for a pen, drawn with the mouse in a paint program.
    Strokes,
    Page,
    Other,
}

const KIT: &[(&str, &str)] = &[
    ("deck.py", include_str!("../kit/deck.py")),
    ("doc.py", include_str!("../kit/doc.py")),
    ("kit3d.py", include_str!("../kit/kit3d.py")),
    ("run3d.py", include_str!("../kit/run3d.py")),
    ("run.py", include_str!("../kit/run.py")),
];
const PACKAGES: &[&str] = &["python-pptx==1.0.2", "python-docx==1.2.0", "openpyxl==3.1.5", "matplotlib==3.11.2", "pillow==13.0.0", "numpy==2.6.0"];

impl Kind {
    fn prompt(self) -> &'static str {
        match self {
            Kind::Slides => include_str!("../kit/slides.md"),
            Kind::Document => include_str!("../kit/document.md"),
            Kind::Sheet => include_str!("../kit/sheet.md"),
            Kind::Model => include_str!("../kit/model.md"),
            Kind::Drawing => include_str!("../kit/drawing.md"),
            Kind::Strokes => include_str!("../kit/strokes.md"),
            Kind::Page => include_str!("../kit/page.md"),
            Kind::Other => include_str!("../kit/other.md"),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Kind::Slides => "presentation",
            Kind::Document => "document",
            Kind::Sheet => "spreadsheet",
            Kind::Model => "3D model",
            Kind::Drawing | Kind::Strokes => "drawing",
            Kind::Page => "page",
            Kind::Other => "file",
        }
    }
    fn needs_python(self) -> bool {
        matches!(self, Kind::Slides | Kind::Document | Kind::Sheet | Kind::Other)
    }
}

const VERBS: &str = r"(?:make|create|build|design|draw|sketch|paint|model|sculpt|write|draft|generate|prepare|compose|do|produce|illustrate|render|animate|put together|give me|i want|i need|code|program)";

type Patterns = (Regex, Vec<(Kind, Regex)>, Regex, Regex);

/// What someone wants made, when it is something to make and not something to click.
pub fn wanted(said: &str) -> Option<Kind> {
    static RE: OnceLock<Patterns> = OnceLock::new();
    let (ask, nouns, shape, blank) = RE.get_or_init(|| {
        let r = |s: &str| Regex::new(s).expect("valid");
        (
            r(&format!(r"(?:^|\b(?:and|then|you|you to|want to|like to) )(?P<verb>{VERBS}) (?:me |us |up )?(?P<what>.+)$")),
            [
                // The first that fits wins, so the more specific ones come first.
                (Kind::Slides, r"\b(?:presentation|power ?points?|slides?|slide ?(?:deck|show)|pitch deck|pptx)\b"),
                (Kind::Sheet, r"\b(?:spread ?sheet|excel|xlsx|workbook)\b"),
                (Kind::Model, r"\b(?:blender|3 ?d)\b"),
                (Kind::Other, r"\b(?:bar chart|pie chart|line chart|chart|graph|plot|song|tune|melody|beat|jingle|sound effect|piece of music|music|gif)\b"),
                (Kind::Page, r"\b(?:web ?sites?|web ?page|landing page|html|(?:browser |web |video )?game|web ?app|app)\b"),
                (Kind::Document, r"\b(?:letter|essay|report|resume|résumé|cv|word doc(?:ument)?|document|docx|article|story|poem|contract|proposal|handout|recipe|itinerary|business plan|lesson plan|speech|press release|flyer)\b"),
                (Kind::Drawing, r"\b(?:picture|drawing|illustration|logo|icon|poster|wallpaper|painting|sketch|cartoon|diagram|svg|vector)\b"),
            ]
            .map(|(k, s)| (k, r(s)))
            .into(),
            r(r"^(?:a |an |the )?(?:straight |big |small |red |blue |green |black )*(?:line|circle|rectangle|square|box|arrow|curve|selection|shape)s?\b"),
            r(r"^(?:a |an |some )?(?:(?:new|blank|empty|simple) )*(?:presentation|power ?point|slides?|slide ?(?:deck|show)|spread ?sheet|excel(?: file| sheet)?|workbook|document|word doc(?:ument)?|report|letter|drawing|picture|sketch|web ?page|web ?site|app|game|chart|graph)$"),
        )
    });
    let s = norm(said);
    if ["how", "what", "why", "who", "when", "where", "which", "is", "are", "does", "did", "search", "find", "watch", "google", "look"].contains(&s.split(' ').next()?) {
        return None;
    }
    let c = ask.captures(&s)?;
    let (verb, what) = (&c["verb"], &c["what"]);
    // "Make the presentation fullscreen" and "make it bigger" are about something that is there.
    if ["the ", "this ", "that ", "these ", "it ", "them ", "my "].iter().any(|w| what.starts_with(w)) && !["draw", "sketch", "paint", "model"].contains(&verb) {
        return None;
    }
    if ["sure", "it", "that", "this", "something"].contains(&what) || blank.is_match(what) {
        return None;
    }
    // What it is comes before what it is about: "a presentation about 3D games" is a presentation.
    let topic = [" about ", " that ", " which ", " explaining ", " on how ", " for ", " with ", " of ", " to ", " asking "].iter().filter_map(|w| what.find(w)).min().unwrap_or(what.len());
    let draws = ["draw", "sketch", "paint", "illustrate"].contains(&verb);
    if draws && shape.is_match(what) && what.split(' ').count() < 14 {
        return None;
    }
    let find = |part: &str| nouns.iter().find(|(_, r)| r.is_match(part)).map(|(k, _)| *k);
    if s.contains("blender") {
        return Some(Kind::Model);
    }
    if let Some(k) = find(&what[..topic]).filter(|k| !draws || matches!(k, Kind::Model | Kind::Drawing)) {
        return Some(k);
    }
    static END: OnceLock<Regex> = OnceLock::new();
    // "... in powerpoint", "... as a spreadsheet", "... for a presentation"
    let end = END.get_or_init(|| Regex::new(r"\b(?:in|as|with|using) (?:a |an )?(?:microsoft |libreoffice )?(power ?point|presentation|slides|impress|excel|spread ?sheet|calc|word|writer|document|svg|html)$").expect("valid"));
    if let Some(e) = end.captures(&s).filter(|_| !draws) {
        return Some(match &e[1] {
            "excel" | "spreadsheet" | "spread sheet" | "calc" => Kind::Sheet,
            "word" | "writer" | "document" => Kind::Document,
            "svg" => Kind::Drawing,
            "html" => Kind::Page,
            _ => Kind::Slides,
        });
    }
    (draws || verb == "sculpt" || (verb == "model" && ["a ", "an ", "some "].iter().any(|a| what.starts_with(a))))
        .then_some(if draws { Kind::Drawing } else { Kind::Model })
}

/// Whether it asks for a change to something that exists.
pub fn changes(said: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(?:make (?:it|them|the|this|that|everything)|change|add|remove|delete|move|give (?:it|them|the)|turn (?:it|the)|replace|use|also|increase|decrease|reduce|enlarge|shorten|expand|rename|fix|swap|rewrite|translate|recolou?r|colou?r|paint (?:it|the)|put|include|update|redo|try again|it should|there should|the .+ (?:should|is too|are too|needs|need))\b").expect("valid")
    });
    re.is_match(&norm(said))
}

/// What was made last, so that "make the roof red" has something to work on.
#[derive(Clone)]
struct Project {
    kind: Kind,
    goal: String,
    source: String,
    /// How its window is titled.
    title: String,
    at: Instant,
}

pub struct Made {
    pub kind: Kind,
    /// What to open. Empty for strokes.
    pub file: PathBuf,
    pub source: String,
    /// The model looked at it and still saw a problem.
    pub doubt: Option<String>,
}

pub struct Maker {
    cfg: config::Maker,
    last: Mutex<Option<Project>>,
}

impl Maker {
    pub fn new(cfg: config::Maker) -> Self {
        Self { cfg, last: Mutex::new(None) }
    }

    pub fn ready(&self) -> bool {
        !self.cfg.url.is_empty() && crate::net::healthy(&self.cfg.url)
    }

    /// The last thing made, if this asks to change it. Its window is in front, or it is named.
    pub fn revises(&self, said: &str, window: &str) -> Option<Kind> {
        let last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let p = last.as_ref().filter(|p| p.at.elapsed() < Duration::from_secs(3 * 3600))?;
        let named = format!(" {} ", norm(said));
        let word: &[&str] = match p.kind {
            Kind::Slides => &[" presentation ", " slide ", " slides ", " deck ", " powerpoint "],
            Kind::Document => &[" document ", " letter ", " essay ", " report ", " text "],
            Kind::Sheet => &[" spreadsheet ", " sheet "],
            Kind::Model => &[" model ", " scene ", " blender "],
            Kind::Drawing => &[" drawing ", " picture ", " logo "],
            Kind::Strokes => return None,
            Kind::Page => &[" page ", " website ", " game "],
            Kind::Other => return None,
        };
        let front = !p.title.is_empty() && window.to_lowercase().contains(&p.title.to_lowercase());
        (changes(said) && (front || word.iter().any(|w| named.contains(w)))).then_some(p.kind)
    }

    /// Makes it, and saves it where the user finds it.
    pub fn make(&self, goal: &str, kind: Kind, revise: bool, stop: &Stop, show: &dyn Fn(&str)) -> Result<Made> {
        let old = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone().filter(|_| revise);
        if kind == Kind::Model && !has("blender") {
            bail!("Blender is not installed");
        }
        let python = if kind.needs_python() { Some(tools(stop, show)?) } else { None };
        if !matches!(kind, Kind::Drawing | Kind::Strokes | Kind::Page) && !has("bwrap") {
            bail!("I need bubblewrap to run this safely; please install the bubblewrap package");
        }
        let kit = state().join("kit");
        std::fs::create_dir_all(&kit)?;
        for (name, text) in KIT {
            std::fs::write(kit.join(name), text)?;
        }
        let jobs = state().join("jobs");
        // Only the newest attempts are worth keeping.
        std::fs::remove_dir_all(&jobs).ok();

        let mut talk = vec![json!({"role": "system", "content": kind.prompt()})];
        match &old {
            Some(p) => {
                talk.push(json!({"role": "user", "content": p.goal}));
                talk.push(json!({"role": "assistant", "content": format!("```{}\n{}\n```", lang(kind), p.source.trim_end())}));
                talk.push(json!({"role": "user", "content": format!("{goal}\nKeep everything else as it is. Reply with the complete new version.")}));
            }
            None => talk.push(json!({"role": "user", "content": goal})),
        }
        let begin = talk.len();
        let mut good: Option<(PathBuf, String)> = None;
        let mut doubt = None;
        let (mut failures, mut looks, mut turn) = (0, 0, 0);
        loop {
            turn += 1;
            let verb = match (failures, looks) {
                (0, 0) if revise => "changing it",
                (0, 0) => "writing it",
                (0, _) => "improving it",
                _ => "fixing a mistake",
            };
            show(verb);
            let reply = self.ask(&talk, 9000, stop, &|n| show(&format!("{verb} · {n} lines")))?;
            let source = code(&reply, lang(kind));
            let dir = jobs.join(turn.to_string());
            std::fs::create_dir_all(&dir)?;
            show(if kind == Kind::Model { "building it in Blender" } else { "putting it together" });
            match build(kind, &source, &dir, &kit, python.as_deref(), stop) {
                Ok(file) => {
                    good = Some((file, source.clone()));
                    // A second drawing takes minutes and is rarely better.
                    let looked = kind == Kind::Model && looks < self.cfg.reviews;
                    if !looked {
                        break;
                    }
                    looks += 1;
                    show("looking at the result");
                    let pictures: Vec<Value> = ["preview.png", "preview2.png"].iter().filter_map(|n| std::fs::read(dir.join(n)).ok()).map(picture).collect();
                    let q = format!("{} The request was: \"{goal}\".\nLook closely. Is it recognisable, complete and well proportioned? Does any part float, stick out, sit in the wrong place, or hide something? If it is good, reply only: OK\nOtherwise describe each problem and its cause in the numbers, in at most 80 words, starting with PROBLEM:", if kind == Kind::Model { "These pictures show the result from the front right and from behind." } else { "This is the result." });
                    let mut content = pictures;
                    content.push(json!({"type": "text", "text": q}));
                    let mut with = vec![json!({"role": "system", "content": "You check pictures of finished work strictly and honestly."})];
                    with.push(json!({"role": "user", "content": content}));
                    // A server without eyes answers with an error; then the first version stands.
                    let verdict = match self.ask(&with, 300, stop, &|_| {}) {
                        Ok(v) => v,
                        Err(e) if stop.load(Ordering::SeqCst) => return Err(e),
                        Err(_) => break,
                    };
                    let Some((_, problem)) = verdict.split_once("PROBLEM:") else {
                        doubt = None;
                        break;
                    };
                    doubt = Some(problem.trim().to_string());
                    talk.truncate(begin);
                    talk.push(json!({"role": "assistant", "content": reply}));
                    talk.push(json!({"role": "user", "content": format!("I looked at pictures of the result. {}\nCorrect this. Reply with the complete new version.", problem.trim())}));
                    failures = 0;
                }
                Err(e) if stop.load(Ordering::SeqCst) || e.downcast_ref::<NoSandbox>().is_some() => return Err(e),
                Err(e) => {
                    failures += 1;
                    if failures > 3 {
                        if good.is_some() {
                            break;
                        }
                        eprintln!("make: {e:#}");
                        bail!("I could not get the {} to work", kind.name());
                    }
                    talk.truncate(begin);
                    talk.push(json!({"role": "assistant", "content": reply}));
                    talk.push(json!({"role": "user", "content": format!("It failed:\n{e:#}\nReply with the complete corrected version.")}));
                }
            }
        }
        let (built, source) = good.context("nothing was made")?;
        let named = title_of(kind, &source).unwrap_or_else(|| topic(if revise { old.as_ref().map_or(goal, |p| &p.goal) } else { goal }));
        let file = if kind == Kind::Strokes { PathBuf::new() } else { self.keep(&built, &named, kind)? };
        let title = match kind {
            // Browsers show the page's own title.
            Kind::Page => named.clone(),
            _ => file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        };
        let goal = old.map_or(goal.to_string(), |p| format!("{}. {goal}", p.goal.trim_end_matches('.')));
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(Project { kind, goal, source: source.clone(), title, at: Instant::now() });
        Ok(Made { kind, file, source, doubt })
    }

    /// Copies the result into the user's documents, never over something that is there.
    fn keep(&self, built: &Path, name: &str, kind: Kind) -> Result<PathBuf> {
        let folder = folder(&self.cfg.folder);
        std::fs::create_dir_all(&folder).with_context(|| format!("could not make {}", folder.display()))?;
        let name: String = name.chars().map(|c| if c.is_alphanumeric() || " -_&,'".contains(c) { c } else { ' ' }).collect();
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        let name: String = name.chars().take(60).collect();
        let name = if name.trim().is_empty() { kind.name() } else { name.trim() };
        let ext = |p: &Path| p.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        let stem = (1..).map(|i| if i == 1 { name.to_string() } else { format!("{name} {i}") });
        let mut files = vec![built.to_path_buf()];
        // A drawing also comes as the vector file it was drawn in.
        if kind == Kind::Drawing {
            files.push(built.with_file_name("result.svg"));
        }
        for stem in stem {
            let to: Vec<PathBuf> = files.iter().map(|f| folder.join(format!("{stem}.{}", ext(f)))).collect();
            if to.iter().any(|t| t.exists()) {
                continue;
            }
            for (f, t) in files.iter().zip(&to) {
                std::fs::copy(f, t).with_context(|| format!("could not save {}", t.display()))?;
            }
            return Ok(to[0].clone());
        }
        unreachable!("the names never run out")
    }

    /// One reply. `count` hears how many lines there are so far.
    fn ask(&self, talk: &[Value], tokens: u32, stop: &Stop, count: &dyn Fn(usize)) -> Result<String> {
        let mut body = json!({
            "model": self.cfg.model, "messages": talk, "max_tokens": tokens, "stream": true, "cache_prompt": true,
            "temperature": 0.6, "top_p": 0.9, "top_k": 20,
        });
        let effort = if tokens > 1000 { self.cfg.thinking.as_str() } else { "off" };
        body["chat_template_kwargs"] = match effort {
            "off" => json!({"enable_thinking": false}),
            e => json!({"enable_thinking": true, "reasoning_effort": e}),
        };
        if effort != "off" {
            body["max_tokens"] = (tokens + 8000).into();
        }
        let (tx, rx) = channel::<Result<String>>();
        let over = Arc::new(AtomicBool::new(false));
        let (quit, cfg) = (over.clone(), self.cfg.clone());
        // On its own thread, so that "stop" works while the model is still reading.
        std::thread::spawn(move || {
            let r = (|| -> Result<()> {
                let url = format!("{}/chat/completions", cfg.url.trim_end_matches('/'));
                let mut r = crate::net::agent(cfg.timeout_s)
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .send(body.to_string().as_bytes())
                    .with_context(|| format!("the maker model is not reachable at {}", cfg.url))?;
                if !r.status().is_success() {
                    let text = r.body_mut().read_to_string().unwrap_or_default();
                    bail!("maker model error {}: {}", r.status(), text.chars().take(200).collect::<String>());
                }
                for line in BufReader::new(r.into_body().into_reader()).lines() {
                    if quit.load(Ordering::SeqCst) {
                        break;
                    }
                    let line = line.context("the maker model's reply was cut off")?;
                    let Some(data) = line.strip_prefix("data: ").filter(|d| *d != "[DONE]") else { continue };
                    let v: Value = serde_json::from_str(data)?;
                    if let Some(e) = v.get("error") {
                        bail!("maker model error: {e}");
                    }
                    if let Some(t) = v["choices"][0]["delta"]["content"].as_str() {
                        if tx.send(Ok(t.to_string())).is_err() {
                            break;
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = r {
                tx.send(Err(e)).ok();
            }
        });
        let _guard = Quit(over);
        let (mut text, mut lines) = (String::new(), 0);
        loop {
            if stop.load(Ordering::SeqCst) {
                bail!("Stopped");
            }
            match rx.recv_timeout(Duration::from_millis(60)) {
                Ok(t) => {
                    text.push_str(&t?);
                    let n = text.matches('\n').count();
                    if n > lines {
                        lines = n;
                        count(n);
                    }
                    // Whatever comes after the script only takes time.
                    if t_closed(&text) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if text.trim().is_empty() {
            bail!("the maker model sent nothing");
        }
        Ok(text)
    }
}

struct Quit(Arc<AtomicBool>);
impl Drop for Quit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Whether a code block of some size has been opened and closed again.
fn t_closed(text: &str) -> bool {
    text.find("```").is_some_and(|a| text[a + 3..].find("\n```").is_some_and(|b| b > 200))
}

fn picture(png: Vec<u8>) -> Value {
    json!({"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png))}})
}

fn lang(kind: Kind) -> &'static str {
    match kind {
        Kind::Drawing | Kind::Strokes => "svg",
        Kind::Page => "html",
        _ => "python",
    }
}

/// The longest code block of a reply, or all of it when there is none.
fn code(reply: &str, lang: &str) -> String {
    let mut best = "";
    let mut rest = reply;
    while let Some(i) = rest.find("```") {
        let body = &rest[i + 3..];
        let body = body.split_once('\n').map_or("", |b| b.1);
        let end = body.find("\n```").unwrap_or(body.len());
        if end > best.len() {
            best = &body[..end];
        }
        rest = body.get(end + 4..).unwrap_or("");
    }
    let s = if best.is_empty() { reply } else { best };
    let tag = match lang {
        "svg" => "<svg",
        "html" => "<!doctype",
        _ => return s.to_string(),
    };
    s.to_ascii_lowercase().find(tag).map_or(s, |i| &s[i..]).to_string()
}

fn build(kind: Kind, source: &str, dir: &Path, kit: &Path, python: Option<&Path>, stop: &Stop) -> Result<PathBuf> {
    match kind {
        Kind::Drawing | Kind::Strokes => {
            let png = crate::pen::render(source, 1600)?;
            std::fs::write(dir.join("result.svg"), source)?;
            std::fs::write(dir.join("result.png"), &png)?;
            std::fs::write(dir.join("preview.png"), crate::pen::render(source, 1000)?)?;
            Ok(dir.join("result.png"))
        }
        Kind::Page => {
            let s = source.to_ascii_lowercase();
            if !s.contains("</html>") {
                bail!("the page is not complete; </html> is missing");
            }
            for far in ["src=\"http", "src='http", "@import url(http", "@import \"http"] {
                if s.contains(far) {
                    bail!("the page loads something from the internet ({far}...); it has to work without");
                }
            }
            std::fs::write(dir.join("result.html"), source)?;
            Ok(dir.join("result.html"))
        }
        _ => {
            std::fs::write(dir.join("script.py"), source)?;
            let args: Vec<String> = if kind == Kind::Model {
                ["blender", "-b", "--factory-startup", "--python-exit-code", "3", "-P", "/kit/run3d.py", "--", "/job/script.py", "/job"].map(String::from).into()
            } else {
                ["python3", "/kit/run.py", "/job/script.py"].map(String::from).into()
            };
            sandboxed(&args, dir, kit, python, stop)?;
            let found = std::fs::read_dir(dir)?
                .flatten()
                .map(|f| f.path())
                .find(|p| p.file_stem().is_some_and(|s| s == "result") && p.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() > 0));
            found.ok_or_else(|| anyhow!("the script saved no result file"))
        }
    }
}

/// The sandbox itself does not work here, which no other script would change.
#[derive(Debug)]
struct NoSandbox(String);
impl std::fmt::Display for NoSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "the sandbox does not start here ({})", self.0.lines().next().unwrap_or(""))
    }
}
impl std::error::Error for NoSandbox {}

/// Runs a generated script with no network, no access to the user's files, and a time limit.
fn sandboxed(args: &[String], dir: &Path, kit: &Path, python: Option<&Path>, stop: &Stop) -> Result<()> {
    let mut c = Command::new("bwrap");
    c.args(["--unshare-all", "--die-with-parent", "--new-session", "--clearenv", "--cap-drop", "ALL"]);
    c.args(["--ro-bind", "/usr", "/usr", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
    for d in ["/bin", "/sbin", "/lib", "/lib64"] {
        match std::fs::read_link(d) {
            Ok(to) => c.arg("--symlink").arg(to).arg(d),
            Err(_) => c.args(["--ro-bind-try", d, d]),
        };
    }
    for d in ["/opt", "/nix", "/run/current-system", "/etc/fonts", "/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/alternatives", "/etc/localtime", "/etc/libreoffice"] {
        c.args(["--ro-bind-try", d, d]);
    }
    let path = std::env::var("PATH").unwrap_or_default();
    // Only system folders exist in there.
    let path: Vec<&str> = path.split(':').filter(|p| ["/usr", "/bin", "/opt", "/nix", "/run/current-system"].iter().any(|r| p.starts_with(r))).collect();
    let path = if path.is_empty() { "/usr/bin:/bin".into() } else { path.join(":") };
    c.args(["--setenv", "PATH", &path, "--setenv", "HOME", "/tmp", "--setenv", "LANG", "C.UTF-8", "--setenv", "MPLBACKEND", "Agg", "--setenv", "PYTHONDONTWRITEBYTECODE", "1"]);
    c.arg("--ro-bind").arg(kit).arg("/kit");
    if let Some(p) = python {
        c.arg("--ro-bind").arg(p).arg("/py").args(["--setenv", "PYTHONPATH", "/py"]);
    }
    c.arg("--bind").arg(dir).arg("/job").args(["--chdir", "/job", "--"]).args(args);
    let (code, log) = run(c, dir, Duration::from_secs(300), stop)?;
    if log.lines().any(|l| l.starts_with("bwrap:")) {
        bail!(NoSandbox(log));
    }
    if code != 0 {
        bail!("{log}");
    }
    Ok(())
}

/// Runs a command to its end. Returns its exit code and the last useful lines it wrote.
fn run(mut c: Command, dir: &Path, limit: Duration, stop: &Stop) -> Result<(i32, String)> {
    use std::os::unix::process::CommandExt;
    let log = dir.join("log.txt");
    let out = std::fs::File::create(&log)?;
    c.stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out).process_group(0);
    // SAFETY: setrlimit is async-signal-safe and touches only the new process.
    unsafe {
        c.pre_exec(|| {
            let l = libc::rlimit { rlim_cur: 2 << 30, rlim_max: 2 << 30 };
            libc::setrlimit(libc::RLIMIT_FSIZE, &l);
            Ok(())
        });
    }
    let mut child = c.spawn().context("could not start the sandbox")?;
    let start = Instant::now();
    let code = loop {
        if let Some(s) = child.try_wait()? {
            break s.code().unwrap_or(-1);
        }
        let late = start.elapsed() > limit;
        if late || stop.load(Ordering::SeqCst) {
            // SAFETY: the group belongs to the child started above, which has not been reaped.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            child.wait().ok();
            bail!(if late { "it ran for too long and was stopped" } else { "Stopped" });
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    let mut text = Vec::new();
    std::fs::File::open(&log)?.take(4 << 20).read_to_end(&mut text)?;
    let text = String::from_utf8_lossy(&text);
    let noise = ["Saved:", "Fra:", "Blender 5", "Blender 4", "Blender quit", "ALSOFT", "| Rendering", "Time:"];
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty() && !noise.iter().any(|n| l.contains(n))).collect();
    let tail = lines[lines.len().saturating_sub(18)..].join("\n");
    let skip = tail.chars().count().saturating_sub(1800);
    Ok((code, tail.chars().skip(skip).collect()))
}

/// The Python packages for documents. Fetched once, into Sky Crash's own folder.
fn tools(stop: &Stop, show: &dyn Fn(&str)) -> Result<PathBuf> {
    let v = Command::new("python3").args(["-c", "import sys; print('%d.%d' % sys.version_info[:2])"]).output().context("python3 is not installed")?;
    let v = String::from_utf8_lossy(&v.stdout).trim().to_string();
    if v.is_empty() {
        bail!("python3 does not work here");
    }
    let dir = data().join(format!("python-{v}"));
    if dir.join("ready").exists() {
        return Ok(dir);
    }
    show("getting the tools for this, only this once");
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir)?;
    let mut c;
    if has("uv") {
        c = Command::new("uv");
        c.args(["pip", "install", "--quiet", "--python", &format!("python{v}"), "--only-binary", ":all:", "--target"]).arg(&dir);
    } else {
        let venv = state().join("venv");
        std::fs::remove_dir_all(&venv).ok();
        std::fs::create_dir_all(state())?;
        let mut m = Command::new("python3");
        m.args(["-m", "venv"]).arg(&venv);
        let (code, log) = run(m, &dir, Duration::from_secs(120), stop)?;
        if code != 0 {
            bail!("python3 could not make a place for its packages: {log}");
        }
        c = Command::new(venv.join("bin/python"));
        c.args(["-m", "pip", "install", "--quiet", "--disable-pip-version-check", "--only-binary", ":all:", "--target"]).arg(&dir);
    }
    c.args(PACKAGES);
    let (code, log) = run(c, &dir, Duration::from_secs(600), stop)?;
    std::fs::remove_dir_all(state().join("venv")).ok();
    if code != 0 {
        eprintln!("make: {log}");
        bail!("I could not download the Python packages for this");
    }
    std::fs::write(dir.join("ready"), PACKAGES.join("\n"))?;
    Ok(dir)
}

/// What the work calls itself, for the file name.
fn title_of(kind: Kind, source: &str) -> Option<String> {
    static RE: OnceLock<[Regex; 2]> = OnceLock::new();
    let [call, page] = RE.get_or_init(|| [r#"(?:Deck|Doc)\(\s*(?:title\s*=\s*)?(?:"([^"\n]{3,80})"|'([^'\n]{3,80})')"#, r"(?is)<title>\s*([^<]{2,80}?)\s*</title>"].map(|r| Regex::new(r).expect("valid")));
    let c = match kind {
        Kind::Slides | Kind::Document => call.captures(source)?,
        Kind::Page => page.captures(source)?,
        _ => return None,
    };
    let t = c.iter().skip(1).flatten().next()?.as_str().trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// "Draw a fox sitting in the snow" is called "Fox sitting in the snow".
fn topic(goal: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!(r"^.*?\b{VERBS} (?:me |us |up )?(?:a |an |some |the )?(?:(?:3 ?d )?(?:model|picture|drawing|scene|sketch) of (?:a |an |the )?)?(.+?)(?: (?:in|with|using) (?:blender|inkscape|krita|gimp|excel|libreoffice)(?: .*)?)?$")).expect("valid")
    });
    let s = norm(goal);
    let t = re.captures(&s).and_then(|c| c.get(1)).map_or(s.as_str(), |m| m.as_str());
    let end = [" with ", " asking ", " that ", " which ", " using ", " so that ", " because "].iter().filter_map(|w| t.find(w)).min().unwrap_or(t.len());
    let mut w: Vec<&str> = t[..end].split(' ').take(8).collect();
    while w.len() > 1 && ["a", "an", "the", "of", "to", "for", "and", "in", "on", "at", "about", "my"].contains(&w[w.len() - 1]) {
        w.pop();
    }
    let t = w.join(" ");
    let mut c = t.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

pub fn has(tool: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}
fn state() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME").map_or(home().join(".local/state"), PathBuf::from).join("sky-crash/make")
}
fn data() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map_or(home().join(".local/share"), PathBuf::from).join("sky-crash")
}

fn folder(set: &str) -> PathBuf {
    if !set.is_empty() {
        return set.strip_prefix("~/").map_or(PathBuf::from(set), |r| home().join(r));
    }
    let docs = Command::new("xdg-user-dir").arg("DOCUMENTS").output().ok().map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    // Without that setting the tool answers with the home folder.
    docs.filter(|d| d.is_absolute() && *d != home()).unwrap_or_else(|| home().join("Documents")).join("Sky Crash")
}

/// An empty sheet of a good size, for paint programs that start with a tiny one.
pub fn blank(goal: &str) -> Result<PathBuf> {
    let dir = state().join("sheets");
    std::fs::create_dir_all(&dir)?;
    let name = topic(goal.split(" and ").last().unwrap_or(goal)).replace('/', " ");
    let f = dir.join(format!("{name}.png"));
    std::fs::write(&f, crate::pen::empty(1300, 820)?)?;
    Ok(f)
}

/// Opens it in the app that was named, or the usual one. False when no app here can.
pub fn open(m: &Made, said: &str) -> Result<bool> {
    let quiet = |c: &mut Command| -> Result<()> {
        use std::os::unix::process::CommandExt;
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn()?;
        std::thread::spawn(move || child.wait());
        Ok(())
    };
    if m.kind == Kind::Model {
        quiet(Command::new("blender").arg(&m.file))?;
        return Ok(true);
    }
    let said = format!(" {} ", norm(said));
    if m.kind == Kind::Drawing {
        for app in ["inkscape", "krita", "gimp"] {
            if said.contains(&format!(" {app} ")) && has(app) {
                let f = if app == "inkscape" { m.file.with_extension("svg") } else { m.file.clone() };
                quiet(Command::new(app).arg(f))?;
                return Ok(true);
            }
        }
    }
    let ask = |a: &[&str]| Command::new("xdg-mime").args(a).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let file = m.file.to_string_lossy();
    let mime = match m.file.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation".into(),
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document".into(),
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".into(),
        "html" => "text/html".into(),
        "png" => "image/png".into(),
        "gif" => "image/gif".into(),
        "svg" => "image/svg+xml".into(),
        "wav" => "audio/x-wav".into(),
        _ => ask(&["query", "filetype", &file]),
    };
    if ask(&["query", "default", &mime]).is_empty() {
        let office = m.file.extension().is_some_and(|e| ["pptx", "docx", "xlsx"].iter().any(|x| e == *x));
        let app = if office { ["libreoffice", "soffice", "onlyoffice-desktopeditors"].into_iter().find(|a| has(a)) } else { None };
        let Some(app) = app.or(["firefox", "chromium"].into_iter().find(|a| !office && has(a))) else { return Ok(false) };
        quiet(Command::new(app).arg(&m.file))?;
        return Ok(true);
    }
    quiet(Command::new("xdg-open").arg(&m.file))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_what_is_wanted() {
        for (s, k) in [
            ("Make a PowerPoint about why bees matter.", Kind::Slides),
            ("create a presentation for investors about my coffee startup", Kind::Slides),
            ("open powerpoint and make a presentation about 3d games", Kind::Slides),
            ("can you do a powerpoint on the roman empire", Kind::Slides),
            ("explain photosynthesis and make 5 slides about it", Kind::Slides),
            ("make a monthly household budget spreadsheet with a chart", Kind::Sheet),
            ("make a workout plan in excel", Kind::Sheet),
            ("model a wooden chair in blender", Kind::Model),
            ("open blender and make a donut", Kind::Model),
            ("make a 3D model of a castle", Kind::Model),
            ("draw a cat", Kind::Drawing),
            ("draw me a fox sitting in the snow", Kind::Drawing),
            ("design a logo for a bakery", Kind::Drawing),
            ("write a letter to my landlord asking to fix the heating", Kind::Document),
            ("write an essay about the moon", Kind::Document),
            ("make a snake game", Kind::Page),
            ("build a website for my dog walking business", Kind::Page),
            ("make a bar chart of the tallest mountains", Kind::Other),
            ("compose a calm piano tune", Kind::Other),
        ] {
            assert_eq!(wanted(s), Some(k), "{s}");
        }
        for s in [
            "make the presentation fullscreen", "make it bigger", "create a new document", "make a new folder", "open the presentation", "create a blank spreadsheet",
            "write hello world", "draw a line from the top to the bottom", "draw a circle around the button", "how do I make a website", "add a sourdough to the cart",
            "go to hugging face and search for qwen 4", "open minecraft and launch the game", "make a new tab", "write an email to Anna", "play a game", "open up tetris",
            "do the dishes", "make sure it is saved", "search youtube for how to draw a cat",
        ] {
            assert_eq!(wanted(s), None, "{s}");
        }
    }

    #[test]
    fn knows_changes() {
        for s in ["make the roof red", "make it bigger", "add a slide about honey", "Change the title to Bees", "the legs are too thin", "remove the last slide"] {
            assert!(changes(s), "{s}");
        }
        for s in ["open firefox", "scroll down", "make a presentation about cats", "what is this", "click the Save button"] {
            assert!(!changes(s), "{s}");
        }
    }

    #[test]
    fn takes_the_script_out_of_a_reply() {
        assert_eq!(code("Sure:\n```python\nprint(1)\nprint(2)\n```\nEnjoy", "python"), "print(1)\nprint(2)");
        assert_eq!(code("```svg\n<?xml version=\"1.0\"?>\n<svg a=\"1\"></svg>\n```", "svg"), "<svg a=\"1\"></svg>");
        assert_eq!(code("<svg></svg>", "svg"), "<svg></svg>");
        assert_eq!(code("```python\ncut off", "python"), "cut off");
    }

    #[test]
    fn names_files() {
        assert_eq!(title_of(Kind::Slides, "d = Deck(\"Why bees matter\", \"x\")").as_deref(), Some("Why bees matter"));
        assert_eq!(title_of(Kind::Page, "<title> Snake </title>").as_deref(), Some("Snake"));
        assert_eq!(topic("Draw me a fox sitting in the snow."), "Fox sitting in the snow");
        assert_eq!(topic("open blender and model a wooden chair in blender"), "Wooden chair");
        assert_eq!(topic("make a 3d model of a castle"), "Castle");
        assert_eq!(topic("write a letter to my landlord asking to fix the heating"), "Letter to my landlord");
    }
}
