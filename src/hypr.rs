//! Hyprland's IPC socket. One short connection per request, no `hyprctl` process.

use crate::keys::{Chord, MODS};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone)]
pub struct Hypr {
    dir: PathBuf,
    /// Lua sessions (0.55+) take Lua dispatchers; older ones take the classic syntax.
    lua: bool,
}

impl Hypr {
    pub fn connect() -> Result<Self> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").context("not a Hyprland session")?;
        let rt = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        let mut h = Self { dir: PathBuf::from(rt).join("hypr").join(sig), lua: false };
        // Ask the running session, not the config files: 0.55 and 0.56 can run either parser.
        h.lua = h.request("eval return 1")?.trim() != "unknown request";
        Ok(h)
    }

    pub fn request(&self, cmd: &str) -> Result<String> {
        let mut s = UnixStream::connect(self.dir.join(".socket.sock")).context("Hyprland's socket is gone")?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        s.write_all(cmd.as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    fn json(&self, what: &str) -> Result<Value> {
        Ok(serde_json::from_str(&self.request(&format!("j/{what}"))?)?)
    }

    fn run(&self, lua: &str, classic: &str) -> Result<()> {
        let out = self.request(&format!("dispatch {}", if self.lua { lua } else { classic }))?;
        if out.trim() != "ok" {
            bail!("Hyprland: {}", out.trim());
        }
        Ok(())
    }

    /// Name and logical rectangle (x, y, w, h) of the focused monitor.
    pub fn focused_monitor(&self) -> Result<(String, [f64; 4])> {
        let v = self.json("monitors")?;
        let list = v.as_array().context("no monitors")?;
        let m = list.iter().find(|m| m["focused"] == true).or(list.first()).context("no monitors")?;
        let f = |k: &str| m[k].as_f64().unwrap_or(0.0);
        let scale = f("scale").max(0.1);
        let (mut w, mut h) = (f("width") / scale, f("height") / scale);
        if m["transform"].as_i64().unwrap_or(0) % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        Ok((m["name"].as_str().unwrap_or("").into(), [f("x"), f("y"), w, h]))
    }

    /// (class, title, rectangle) of the focused window.
    pub fn active_window(&self) -> Result<Option<(String, String, [f64; 4])>> {
        let v = self.json("activewindow")?;
        if v.get("class").is_none() {
            return Ok(None);
        }
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        let n = |k: &str, i: usize| v[k][i].as_f64().unwrap_or(0.0);
        Ok(Some((s("class"), s("title"), [n("at", 0), n("at", 1), n("size", 0), n("size", 1)])))
    }

    pub fn cursor(&self) -> Result<(f64, f64)> {
        let out = self.request("cursorpos")?;
        let (x, y) = out.split_once(',').context("bad cursorpos")?;
        Ok((x.trim().parse()?, y.trim().parse()?))
    }

    /// Closes the focused window, or every window whose class fits `names`. None when nothing fits,
    /// otherwise whether they are really gone.
    pub fn close(&self, names: Option<&[String]>) -> Result<Option<bool>> {
        let addrs = |v: &Value| -> Vec<String> {
            let one = |c: &Value| c["address"].as_str().filter(|a| a.len() > 3).map(String::from);
            match names {
                None => one(v).into_iter().collect(),
                Some(n) => v.as_array().into_iter().flatten().filter(|c| crate::desk::same_app(n, c["class"].as_str().unwrap_or(""), c["title"].as_str().unwrap_or(""))).filter_map(one).collect(),
            }
        };
        let hit = addrs(&self.json(if names.is_some() { "clients" } else { "activewindow" })?);
        if hit.is_empty() {
            return Ok(None);
        }
        for a in &hit {
            self.run(&format!("hl.dsp.window.close({{ window = \"address:{a}\" }})"), &format!("closewindow address:{a}"))?;
        }
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(60));
            let now = self.json("clients")?;
            if !now.as_array().into_iter().flatten().any(|c| hit.iter().any(|h| c["address"] == h.as_str())) {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }
    pub fn fullscreen(&self) -> Result<()> {
        self.run("hl.dsp.window.fullscreen()", "fullscreen 0")
    }
    pub fn float(&self) -> Result<()> {
        self.run("hl.dsp.window.float({ action = \"toggle\" })", "togglefloating")
    }
    /// `n` is a number, or a relative form such as "e+1".
    pub fn workspace(&self, n: &str) -> Result<()> {
        self.run(&format!("hl.dsp.focus({{ workspace = {} }})", lua_ws(n)), &format!("workspace {n}"))
    }
    pub fn move_to_workspace(&self, n: &str) -> Result<()> {
        self.run(&format!("hl.dsp.window.move({{ workspace = {} }})", lua_ws(n)), &format!("movetoworkspace {n}"))
    }

    /// Focuses the most recently used window whose class or title contains `name`.
    pub fn focus(&self, name: &str) -> Result<bool> {
        let v = self.json("clients")?;
        let name = name.to_lowercase();
        let score = |c: &Value| {
            let class = c["class"].as_str().unwrap_or("").to_lowercase();
            let title = c["title"].as_str().unwrap_or("").to_lowercase();
            if class == name { 0 } else if class.contains(&name) { 1 } else if title.contains(&name) { 2 } else { 9 }
        };
        let best = v
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| score(c) < 9)
            .min_by_key(|c| (score(c), c["focusHistoryID"].as_i64().unwrap_or(99)));
        let Some(addr) = best.and_then(|c| c["address"].as_str()) else { return Ok(false) };
        self.run(&format!("hl.dsp.focus({{ window = \"address:{addr}\" }})"), &format!("focuswindow address:{addr}"))?;
        Ok(true)
    }

    /// Binds a chord to one of our global shortcuts for this session.
    /// Returns Ok(false) when the chord already does something else.
    pub fn bind(&self, chord: &Chord, id: &str) -> Result<bool> {
        let binds = self.json("binds")?;
        for b in binds.as_array().into_iter().flatten() {
            let same = b["modmask"].as_u64() == Some(chord.mods as u64)
                && b["submap"].as_str().unwrap_or("").is_empty()
                && b["key"].as_str().unwrap_or("").eq_ignore_ascii_case(chord.name);
            if same {
                // One of ours from before a daemon restart still works: it goes by name.
                return Ok(b["dispatcher"].as_str().unwrap_or("").contains("global"));
            }
        }
        let mods: Vec<String> =
            MODS.iter().filter(|m| chord.mods & m.2 != 0).map(|m| m.3[0].to_uppercase()).collect();
        let out = if self.lua {
            let keys = mods.iter().map(String::as_str).chain([chord.name]).collect::<Vec<_>>().join(" + ");
            self.request(&format!("eval hl.bind(\"{keys}\", hl.dsp.global(\"sky-crash:{id}\"))"))?
        } else {
            self.request(&format!("keyword bind {},{},global,sky-crash:{id}", mods.join(" "), chord.name))?
        };
        if out.trim() != "ok" {
            bail!("Hyprland refused the {id} hotkey: {}", out.trim());
        }
        Ok(true)
    }

    /// Calls `on` for every event name until the session ends.
    pub fn events(&self, mut on: impl FnMut(&str)) -> Result<()> {
        let s = UnixStream::connect(self.dir.join(".socket2.sock"))?;
        for line in BufReader::new(s).lines() {
            on(line?.split(">>").next().unwrap_or(""));
        }
        Ok(())
    }

    pub fn is_lua(&self) -> bool {
        self.lua
    }
}

fn lua_ws(n: &str) -> String {
    if n.chars().all(|c| c.is_ascii_digit()) { n.into() } else { format!("\"{n}\"") }
}
