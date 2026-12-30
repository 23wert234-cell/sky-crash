//! Dexter-1 over its WebSocket (protocol 106).
//!
//! One session plays one gesture. A session can be opened early with the current screen, so the
//! slow image work is finished by the time the instruction is known.

use crate::config;
use crate::frame::View;
use anyhow::{bail, Context, Result};
use rmpv::Value;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const HZ: f64 = 30.0;
/// A press this far (in picture widths) from where the model was looking gets a closer look first.
const NEAR: f64 = 0.02;
/// A closer look may move the press by this much. Beyond it the model has moved on to a next step.
const REFINE: f64 = 0.10;
const MAX_LOOKS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Click,
    Double,
    Right,
    /// Played exactly as the model draws it, until the button is released.
    Drag,
    Hover,
}

impl Gesture {
    pub fn of(instruction: &str) -> Self {
        let l = instruction.to_lowercase();
        match l.split([' ', '-']).next().unwrap_or("") {
            "double" => Self::Double,
            "right" => Self::Right,
            "drag" | "hold" => Self::Drag,
            "hover" => Self::Hover,
            _ => Self::Click,
        }
    }
}

/// What the gesture player needs from the desktop.
pub trait Body {
    fn view(&mut self) -> Result<View>;
    fn cursor(&self) -> Option<(f64, f64)>;
    /// Moves the pointer; fails when the user has taken the mouse.
    fn glide(&mut self, x: f64, y: f64) -> Result<()>;
    fn button(&mut self, right: bool, down: bool) -> Result<()>;
    fn click(&mut self, right: bool, times: u32) -> Result<()>;
    fn check(&self) -> Result<()>;
}

struct Step {
    rows: Vec<[f64; 5]>,
    status: String,
}

impl Step {
    fn press(&self) -> Option<(f64, f64)> {
        self.rows.iter().find(|r| r[2] > 0.5 || r[3] > 0.5).map(|r| (r[0], r[1]))
    }
    fn end(&self) -> (f64, f64) {
        self.rows.last().map_or((0.5, 0.5), |r| (r[0], r[1]))
    }
}

struct Session {
    id: String,
    t0: Instant,
    frame: i64,
    view: View,
    fresh: bool,
}

pub struct Dexter {
    cfg: config::Dexter,
    ws: Option<WebSocket<TcpStream>>,
    warmed: Vec<(u32, u32)>,
    size: Option<(u32, u32)>,
    open: Option<Session>,
    n: u64,
    pub looks: usize,
}

fn map(kind: &str, fields: Vec<(&str, Value)>) -> Vec<u8> {
    let mut m = vec![(Value::from("type"), Value::from(kind))];
    m.extend(fields.into_iter().map(|(k, v)| (Value::from(k), v)));
    let mut out = vec![];
    // Writing to a Vec cannot fail.
    let _ = rmpv::encode::write_value(&mut out, &Value::Map(m));
    out
}

fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_map()?.iter().find(|(n, _)| n.as_str() == Some(k)).map(|(_, v)| v)
}
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    get(v, k).and_then(Value::as_str).unwrap_or("")
}
fn dist(a: (f64, f64), b: (f64, f64), v: &View) -> f64 {
    (a.0 - b.0).abs().max((a.1 - b.1).abs() * v.h as f64 / v.w as f64)
}

impl Dexter {
    pub fn new(cfg: config::Dexter) -> Self {
        Self { cfg, ws: None, warmed: vec![], size: None, open: None, n: 0, looks: 0 }
    }

    fn drop_link(&mut self) {
        self.ws = None;
        self.open = None;
        self.size = None;
        self.warmed.clear();
    }

    fn connect(&mut self) -> Result<()> {
        let addr = self.cfg.url.strip_prefix("ws://").context("dexter.url must start with ws://")?;
        let host = addr.split('/').next().unwrap_or(addr);
        let sock = {
            use std::net::ToSocketAddrs;
            let a = host.to_socket_addrs().with_context(|| format!("dexter.url: bad address {host}"))?.next();
            TcpStream::connect_timeout(&a.context("dexter.url: no address")?, Duration::from_secs(3))
                .with_context(|| format!("Dexter-1 is not reachable at {host}"))?
        };
        sock.set_nodelay(true)?;
        sock.set_read_timeout(Some(Duration::from_secs(5)))?;
        let (ws, _) = tungstenite::client(self.cfg.url.as_str(), sock).map_err(|e| anyhow::anyhow!("Dexter-1 handshake: {e}"))?;
        ws.get_ref().set_read_timeout(Some(Duration::from_millis(50)))?;
        self.ws = Some(ws);
        self.send(
            "config",
            vec![
                ("protocol_version", 106.into()),
                ("package_version", "0.1.7".into()),
                ("platform", "linux".into()),
                ("features", Value::Array(vec![])),
            ],
        )?;
        let c = self.recv("server_config", None, &|| Ok(()))?;
        let rule = get(&c, "combine").map(|c| text(c, "name").to_string()).unwrap_or_default();
        if rule != "play_steps" {
            bail!("the server at dexter.url does not serve Dexter-1 steps (combine rule {rule:?})");
        }
        Ok(())
    }

    fn send(&mut self, kind: &str, fields: Vec<(&str, Value)>) -> Result<()> {
        let ws = self.ws.as_mut().context("not connected to Dexter-1")?;
        ws.send(Message::Binary(map(kind, fields).into())).context("the link to Dexter-1 dropped")
    }

    /// Waits for one message kind, skipping leftovers of earlier sessions.
    fn recv(&mut self, kind: &str, session: Option<&str>, check: &dyn Fn() -> Result<()>) -> Result<Value> {
        let end = Instant::now() + Duration::from_secs_f64(self.cfg.timeout_s);
        loop {
            check()?;
            let ws = self.ws.as_mut().context("not connected to Dexter-1")?;
            match ws.read() {
                Ok(Message::Binary(b)) => {
                    let v = rmpv::decode::read_value(&mut &b[..]).context("bad message from Dexter-1")?;
                    let k = text(&v, "type");
                    if k == "view_refused" {
                        bail!("Dexter-1 refused the screen size: {}", text(&v, "reason"));
                    }
                    if k == kind && session.is_none_or(|s| text(&v, "session_id") == s) {
                        return Ok(v);
                    }
                }
                Ok(Message::Close(c)) => bail!("Dexter-1 closed the link: {}", c.map(|c| c.reason.to_string()).unwrap_or_default()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => bail!("the link to Dexter-1 dropped: {e}"),
            }
            if Instant::now() > end {
                bail!("Dexter-1 gave no {kind} within {} s", self.cfg.timeout_s);
            }
        }
    }

    fn end_session(&mut self) -> Result<()> {
        if let Some(s) = self.open.take() {
            self.send("session_end", vec![("session_id", s.id.as_str().into())])?;
        }
        Ok(())
    }

    fn begin(&mut self, view: View) -> Result<()> {
        self.end_session()?;
        let size = (view.w, view.h);
        if self.size != Some(size) {
            let r = || Value::Map([("x", 0), ("y", 0), ("w", size.0), ("h", size.1)].map(|(k, v)| (k.into(), v.into())).to_vec());
            self.send("view", vec![("display", r()), ("wanted", r())])?;
            let got = self.recv("view_set", None, &|| Ok(()))?;
            let side = |k| get(&got, "capture").and_then(|c| get(c, k)).and_then(Value::as_u64);
            if (side("w"), side("h")) != (Some(size.0 as u64), Some(size.1 as u64)) {
                bail!("Dexter-1 did not accept a {}x{} picture", size.0, size.1);
            }
            self.size = Some(size);
        }
        if !self.warmed.contains(&size) {
            self.send("warmup", vec![("frame", Value::Binary(view.jpeg.clone()))])?;
            self.recv("warmup_done", None, &|| Ok(()))?;
            self.warmed.push(size);
        }
        self.n += 1;
        let id = format!("sky{}x{}", std::process::id(), self.n);
        self.send("session_begin", vec![("session_id", id.as_str().into())])?;
        self.open = Some(Session { id: id.clone(), t0: Instant::now(), frame: 0, view, fresh: true });
        self.recv("session_ready", Some(&id), &|| Ok(()))?;
        Ok(())
    }

    /// Runs `f`, and once more on a new connection if the link had gone stale.
    fn linked<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        let had = self.ws.is_some();
        if !had {
            self.connect().inspect_err(|_| self.drop_link())?;
        }
        match f(self) {
            Err(_) if had => {
                self.drop_link();
                self.connect().inspect_err(|_| self.drop_link())?;
                f(self).inspect_err(|_| self.drop_link())
            }
            Err(e) => {
                self.drop_link();
                Err(e)
            }
            ok => ok,
        }
    }

    /// Whether a session is already waiting on exactly this screen.
    fn has(&self, view: &View) -> bool {
        self.ws.is_some() && self.open.as_ref().is_some_and(|s| s.view.jpeg == view.jpeg)
    }

    /// Opens a session on the current screen before the instruction is known.
    pub fn prefetch(&mut self, view: View, at: (f64, f64), check: &dyn Fn() -> Result<()>) -> Result<()> {
        self.linked(|d| {
            d.begin(view.clone())?;
            d.instruct("Wait")
        })?;
        if let Err(e) = self.ask([at.0, at.1, 0.0, 0.0, 0.0], check) {
            // Leave this session, so its late answer can never pass for the answer to a real step.
            if self.end_session().is_err() {
                self.drop_link();
            }
            return Err(e);
        }
        Ok(())
    }

    fn instruct(&mut self, what: &str) -> Result<()> {
        let s = self.open.as_ref().context("no Dexter-1 session")?;
        let f = vec![("session_id", s.id.as_str().into()), ("text", what.into()), ("frame_id", s.frame.into())];
        self.send("instruction", f)
    }

    fn ask(&mut self, state: [f64; 5], check: &dyn Fn() -> Result<()>) -> Result<Step> {
        let s = self.open.as_mut().context("no Dexter-1 session")?;
        let now = (s.t0.elapsed().as_secs_f64() * HZ) as i64;
        if !s.fresh {
            s.frame = now.max(s.frame + 1);
        }
        s.fresh = false;
        let id = s.id.clone();
        let f = vec![
            ("session_id", id.as_str().into()),
            ("frame", Value::Binary(s.view.jpeg.clone())),
            ("state", Value::Array(state.iter().map(|v| Value::F64(*v)).collect())),
            ("frame_id", s.frame.into()),
            ("t", Value::F64(s.frame as f64 / HZ)),
            ("request", true.into()),
        ];
        self.send("obs", f)?;
        self.looks += 1;
        let v = self.recv("actions", Some(&id), check)?;
        let rows: Vec<[f64; 5]> = get(&v, "rows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| {
                let r: Vec<f64> = r.as_array()?.iter().filter_map(Value::as_f64).filter(|v| v.is_finite()).collect();
                r.try_into().ok()
            })
            .collect();
        if rows.is_empty() {
            bail!("Dexter-1 sent an empty step");
        }
        Ok(Step { rows, status: text(&v, "step_status").into() })
    }

    /// Plays one instruction. Returns the desktop point where the button went down.
    pub fn act(&mut self, what: &str, gesture: Gesture, body: &mut dyn Body) -> Result<(f64, f64)> {
        self.looks = 0;
        let r = self.play(what, gesture, body);
        if self.ws.is_some() && self.end_session().is_err() {
            self.drop_link();
        }
        r
    }

    fn play(&mut self, what: &str, gesture: Gesture, body: &mut dyn Body) -> Result<(f64, f64)> {
        let view = body.view()?;
        // Reuse the early session only when the screen is still exactly what the model saw.
        if !(self.has(&view) && self.instruct(what).is_ok()) {
            self.linked(|d| {
                d.begin(view.clone())?;
                d.instruct(what)
            })?;
        }
        let mut at = body.cursor().map_or((0.5, 0.5), |(x, y)| view.locate(x, y));
        if gesture == Gesture::Drag {
            return self.drag(what, view, at, body);
        }
        let mut first: Option<(f64, f64)> = None;
        for _ in 0..MAX_LOOKS {
            let step = self.ask([at.0, at.1, 0.0, 0.0, 0.0], &|| body.check())?;
            let press = step.press();
            let done = step.status == "complete";
            let target = match (press, first) {
                (Some(p), Some(f)) => Some(if dist(p, f, &view) <= REFINE { p } else { f }),
                (None, Some(f)) => Some(if dist(step.end(), f, &view) <= REFINE { step.end() } else { f }),
                (Some(p), None) if dist(p, at, &view) <= NEAR => Some(p),
                (Some(p), None) => {
                    first = Some(p);
                    None
                }
                (None, None) if gesture == Gesture::Hover && (done || dist(step.end(), at, &view) <= NEAR) => Some(step.end()),
                (None, None) if step.status == "impossible" => bail!("not found on the screen"),
                (None, None) => None,
            };
            if let Some(t) = target {
                let p = view.to_screen(t.0, t.1);
                body.glide(p.0, p.1)?;
                match gesture {
                    Gesture::Hover => {}
                    Gesture::Double => body.click(false, 2)?,
                    g => body.click(g == Gesture::Right, 1)?,
                }
                return Ok(p);
            }
            at = first.unwrap_or(step.end());
            let p = view.to_screen(at.0, at.1);
            body.glide(p.0, p.1)?;
            // A hover highlight is not a new screen; keeping the picture keeps the server's cache.
            let now = body.view()?;
            if let Some(s) = self.open.as_mut() {
                if now.changed(&s.view) > 0.03 {
                    s.view.jpeg = now.jpeg;
                    s.view.thumb = now.thumb;
                }
            }
        }
        bail!("not found on the screen")
    }

    fn drag(&mut self, _what: &str, view: View, mut at: (f64, f64), body: &mut dyn Body) -> Result<(f64, f64)> {
        let (mut down, mut right, mut start) = (false, false, None);
        for _ in 0..60 {
            let step = self.ask([at.0, at.1, (down && !right) as u8 as f64, (down && right) as u8 as f64, 0.0], &|| body.check())?;
            for r in &step.rows {
                let p = view.to_screen(r[0], r[1]);
                body.glide(p.0, p.1)?;
                at = (r[0], r[1]);
                let want = r[2] > 0.5 || r[3] > 0.5;
                if want && !down {
                    right = r[3] > r[2];
                    start = Some(p);
                    body.button(right, true)?;
                } else if !want && down {
                    body.button(right, false)?;
                    return start.context("nothing was dragged");
                }
                down = want;
                std::thread::sleep(Duration::from_secs_f64(1.0 / HZ));
            }
            if !down && step.status == "impossible" {
                bail!("not found on the screen");
            }
            if let Some(s) = self.open.as_mut() {
                s.view = body.view()?;
            }
        }
        bail!("the drag did not finish")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::{Rect, Shot};
    use crate::frame::Scaler;
    use std::net::TcpListener;

    /// Speaks just enough of protocol 106 to answer each request with the next scripted step.
    fn server(script: Vec<Vec<[f64; 5]>>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut ws = tungstenite::accept(l.accept().unwrap().0).unwrap();
            let (mut seen, mut script) = (vec![], script.into_iter());
            while let Ok(m) = ws.read() {
                let Message::Binary(b) = m else { continue };
                let v = rmpv::decode::read_value(&mut &b[..]).unwrap();
                let id = text(&v, "session_id").to_string();
                let sid = ("session_id", Value::from(id.as_str()));
                let kind = text(&v, "type").to_string();
                let out = match kind.as_str() {
                    "config" => map("server_config", vec![("combine", Value::Map(vec![("name".into(), "play_steps".into())]))]),
                    "view" => map("view_set", vec![("capture", get(&v, "wanted").unwrap().clone())]),
                    "warmup" => map("warmup_done", vec![]),
                    "session_begin" => map("session_ready", vec![sid]),
                    "session_end" => map("session_ended", vec![sid]),
                    "obs" => {
                        let rows = script.next().unwrap();
                        let rows = rows.iter().map(|r| Value::Array(r.iter().map(|v| Value::F64(*v)).collect())).collect();
                        map("actions", vec![sid, ("rows", Value::Array(rows)), ("step_status", "none".into())])
                    }
                    _ => {
                        seen.push(text(&v, "text").to_string());
                        continue;
                    }
                };
                ws.send(Message::Binary(out.into())).unwrap();
                if kind == "session_end" {
                    break;
                }
            }
            seen
        });
        (url, h)
    }

    #[derive(Default)]
    struct Fake {
        log: Vec<String>,
    }
    fn view() -> View {
        let rect = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 562.0 };
        Scaler::new().dexter(&Shot { w: 1000, h: 562, px: vec![9; 1000 * 562 * 4], rect }, None).unwrap()
    }
    impl Body for Fake {
        fn view(&mut self) -> Result<View> {
            Ok(view())
        }
        fn cursor(&self) -> Option<(f64, f64)> {
            Some((500.0, 281.0))
        }
        fn glide(&mut self, _: f64, _: f64) -> Result<()> {
            Ok(())
        }
        fn button(&mut self, _: bool, down: bool) -> Result<()> {
            self.log.push(format!("button {down}"));
            Ok(())
        }
        fn click(&mut self, right: bool, n: u32) -> Result<()> {
            self.log.push(format!("click {right} {n}"));
            Ok(())
        }
        fn check(&self) -> Result<()> {
            Ok(())
        }
    }
    fn run(what: &str, prefetch: bool, script: Vec<Vec<[f64; 5]>>) -> (Result<(f64, f64)>, Vec<String>, Vec<String>) {
        let (url, h) = server(script);
        let mut d = Dexter::new(config::Dexter { url, timeout_s: 3.0 });
        if prefetch {
            d.prefetch(view(), (0.5, 0.5), &|| Ok(())).unwrap();
        }
        let mut b = Fake::default();
        let r = d.act(what, Gesture::of(what), &mut b);
        drop(d);
        (r, b.log, h.join().unwrap())
    }

    #[test]
    fn a_far_press_is_checked_up_close() {
        let (r, log, _) = run("Click x", false, vec![vec![[0.30, 0.5, 1., 0., 0.]], vec![[0.31, 0.5, 1., 0., 0.]]]);
        assert!((r.unwrap().0 - 310.0).abs() < 1.0);
        assert_eq!(log, ["click false 1"]);
    }

    #[test]
    fn a_jump_after_the_press_keeps_the_first_point() {
        let (r, log, _) = run("Double-click x", false, vec![vec![[0.30, 0.5, 1., 0., 0.]], vec![[0.80, 0.5, 1., 0., 0.]]]);
        assert!((r.unwrap().0 - 300.0).abs() < 1.0);
        assert_eq!(log, ["click false 2"]);
    }

    #[test]
    fn prefetch_reuses_the_session() {
        let wait = vec![[0.5, 0.5, 0., 0., 0.]];
        let (r, _, texts) = run("Right-click x", true, vec![wait, vec![[0.505, 0.5, 0., 1., 0.]]]);
        assert!(r.is_ok());
        assert_eq!(texts, ["Wait", "Right-click x"]);
    }

    #[test]
    fn drags_hold_the_button_until_release() {
        let (r, log, _) = run("Drag a to b", false, vec![vec![[0.2, 0.5, 1., 0., 0.], [0.3, 0.5, 1., 0., 0.]], vec![[0.4, 0.5, 1., 0., 0.], [0.4, 0.5, 0., 0., 0.]]]);
        assert!((r.unwrap().0 - 200.0).abs() < 1.0);
        assert_eq!(log, ["button true", "button false"]);
    }
}
