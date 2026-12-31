//! One interface over both desktops: capture the screen, move the pointer, press keys,
//! and ask which window is focused.

use crate::hypr::Hypr;
use crate::kde;
use crate::keys::{keysym, locate, Chord, Extras, CTRL, MODS, SHIFT};
use anyhow::{bail, Context, Result};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_plasma::plasma_window_management::client::{
    org_kde_plasma_window as pw, org_kde_plasma_window_management as pwm,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as scf, zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

/// KWin's fake input protocol, version 6 (adds typing by character).
pub mod fake_input {
    use wayland_client;
    pub mod __interfaces {
        wayland_scanner::generate_interfaces!("protocols/fake-input.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/fake-input.xml");
}
use fake_input::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Hyprland,
    Kde,
    /// Another compositor with the wlr protocols. Works, without window names or hotkeys.
    Wlr,
}

/// Logical desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn of(r: [f64; 4]) -> Self {
        Self { x: r[0], y: r[1], w: r[2], h: r[3] }
    }
    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (w, h) = ((self.x + self.w).min(o.x + o.w) - x, (self.y + self.h).min(o.y + o.h) - y);
        (w > 0.0 && h > 0.0).then_some(Rect { x, y, w, h })
    }
}

/// One monitor's pixels, tightly packed BGRX.
pub struct Shot {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
    pub rect: Rect,
}

impl Shot {
    /// Paints a logical rectangle flat grey, so a model never reads our own HUD.
    pub fn mask(&mut self, r: &Rect) {
        let Some(r) = self.rect.intersect(r) else { return };
        let (sx, sy) = (self.w as f64 / self.rect.w, self.h as f64 / self.rect.h);
        let x0 = ((r.x - self.rect.x) * sx).floor() as usize;
        let x1 = (((r.x + r.w - self.rect.x) * sx).ceil() as usize).min(self.w);
        let y0 = ((r.y - self.rect.y) * sy).floor() as usize;
        let y1 = (((r.y + r.h - self.rect.y) * sy).ceil() as usize).min(self.h);
        for y in y0..y1 {
            self.px[(y * self.w + x0) * 4..(y * self.w + x1) * 4].fill(0x60);
        }
    }
}

/// Whether a window belongs to the app someone named. Titles count only for programs that do not
/// put other people's words there: a browser showing "Spotify" is still the browser.
pub fn same_app(names: &[String], class: &str, title: &str) -> bool {
    let (class, title) = (class.to_lowercase(), title.to_lowercase());
    let last = class.rsplit('.').next().unwrap_or("");
    let shows_pages = ["firefox", "chrom", "brave", "zen", "librewolf", "vivaldi", "edge", "opera", "term", "kitty", "foot", "konsole", "alacritty", "ghostty", "code", "edit", "kate"]
        .iter()
        .any(|b| class.contains(b));
    names.iter().map(|n| n.to_lowercase()).filter(|n| n.len() > 2).any(|n| {
        let words = |s: &str| format!(" {} ", crate::apps::clean(s)).contains(&format!(" {} ", crate::apps::clean(&n)));
        class == n || last == n || words(&class) || (!shows_pages && words(&title))
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Window {
    pub class: String,
    pub title: String,
    pub rect: Option<Rect>,
}

impl Window {
    pub fn is_terminal(&self) -> bool {
        let c = self.class.to_lowercase();
        ["term", "kitty", "konsole", "alacritty", "foot", "ghostty", "wezterm", "rio", "tilix", "xterm", "ptyxis", "kgx"]
            .iter()
            .any(|t| c.contains(t))
    }
}

struct Out {
    wl: wl_output::WlOutput,
    name: String,
    rect: Rect,
    vptr: Option<ZwlrVirtualPointerV1>,
}

struct KWindow {
    wl: pw::OrgKdePlasmaWindow,
    title: String,
    app: String,
    active: bool,
    rect: Option<Rect>,
}

#[derive(Default)]
struct Frame {
    spec: Option<(wl_shm::Format, u32, u32, u32)>,
    ready_to_copy: bool,
    flipped: bool,
    done: Option<bool>,
}

struct Shm {
    spec: (wl_shm::Format, u32, u32, u32),
    map: memmap2::MmapMut,
    buf: wl_buffer::WlBuffer,
}

#[derive(Default)]
struct St {
    outs: Vec<Out>,
    wins: Vec<KWindow>,
    frame: Frame,
}

struct Wl {
    q: EventQueue<St>,
    st: St,
    seat: Option<wl_seat::WlSeat>,
    shm: Option<wl_shm::WlShm>,
    copy: Option<ZwlrScreencopyManagerV1>,
    vptr: Option<ZwlrVirtualPointerManagerV1>,
    kbd: Option<ZwpVirtualKeyboardV1>,
    fake: Option<OrgKdeKwinFakeInput>,
    pool: Option<Shm>,
    extras: Extras,
    kbd_ready: bool,
    pos: Option<(f64, f64)>,
    last_out: usize,
    /// Draw the mouse pointer into screenshots.
    pointer: bool,
    held: Vec<u32>,
    t0: Instant,
}

pub struct Desk {
    pub kind: Kind,
    pub hypr: Option<Hypr>,
    bus: Option<zbus::blocking::Connection>,
    wl: Mutex<Wl>,
}

pub const LEFT: u32 = 0x110;
pub const RIGHT: u32 = 0x111;

impl Desk {
    pub fn open() -> Result<Self> {
        let conn = Connection::connect_to_env().context("no Wayland session (is WAYLAND_DISPLAY set?)")?;
        let (globals, q) = registry_queue_init::<St>(&conn)?;
        let qh = q.handle();
        let has = |name: &str| globals.contents().with_list(|l| l.iter().any(|g| g.interface == name));
        let hypr = Hypr::connect().ok();
        let kind = if hypr.is_some() {
            Kind::Hyprland
        } else if has("org_kde_plasma_window_management") || std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("KDE")) {
            Kind::Kde
        } else {
            Kind::Wlr
        };
        let mut st = St::default();
        let xdg: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1> = globals.bind(&qh, 2..=3, ()).ok();
        for g in globals.contents().clone_list().iter().filter(|g| g.interface == "wl_output") {
            let i = st.outs.len();
            let wl: wl_output::WlOutput = globals.registry().bind(g.name, g.version.min(4), &qh, i);
            if let Some(x) = &xdg {
                x.get_xdg_output(&wl, &qh, i);
            }
            st.outs.push(Out { wl, name: String::new(), rect: Rect::default(), vptr: None });
        }
        let seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=8, ()).ok();
        let kbd = match (&seat, globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ())) {
            (Some(s), Ok(m)) => Some(m.create_virtual_keyboard(s, &qh, ())),
            _ => None,
        };
        let _: Option<pwm::OrgKdePlasmaWindowManagement> = globals.bind(&qh, 13..=16, ()).ok();
        let fake: Option<OrgKdeKwinFakeInput> = globals.bind(&qh, 4..=6, ()).ok();
        if let Some(f) = &fake {
            f.authenticate("Sky Crash".into(), "runs your spoken commands".into());
        }
        let mut wl = Wl {
            seat,
            shm: globals.bind(&qh, 1..=1, ()).ok(),
            copy: globals.bind(&qh, 3..=3, ()).ok(),
            vptr: globals.bind(&qh, 2..=2, ()).ok(),
            kbd,
            fake,
            pool: None,
            extras: Extras::default(),
            kbd_ready: false,
            pos: None,
            last_out: 0,
            pointer: false,
            held: vec![],
            t0: Instant::now(),
            q,
            st,
        };
        wl.sync()?;
        wl.sync()?;
        let bus = if kind == Kind::Kde { Some(zbus::blocking::Connection::session()?) } else { None };
        let desk = Self { kind, hypr, bus, wl: Mutex::new(wl) };
        desk.check()?;
        Ok(desk)
    }

    fn check(&self) -> Result<()> {
        let wl = self.wl();
        if self.kind == Kind::Kde {
            if wl.fake.is_none() {
                bail!("KWin does not let this program move the mouse yet. Run install.sh, then log out and in once");
            }
        } else if wl.copy.is_none() || wl.vptr.is_none() || wl.kbd.is_none() {
            bail!("this compositor lacks wlr screencopy, virtual pointer or virtual keyboard; use Hyprland or KDE Plasma 6");
        }
        Ok(())
    }

    fn wl(&self) -> std::sync::MutexGuard<'_, Wl> {
        self.wl.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn capture(&self) -> Result<Shot> {
        if let Some(bus) = &self.bus {
            let raw = kde::capture(bus)?;
            let mut wl = self.wl();
            wl.sync()?;
            let out = raw.screen.as_ref().and_then(|n| wl.st.outs.iter().find(|o| &o.name == n)).or(wl.st.outs.first());
            let rect = out.map(|o| o.rect).context("no monitors")?;
            let px = pack(&raw.data, raw.w, raw.h, raw.stride, false, if raw.rgb_order { Px::Rgb } else { Px::Bgr });
            return Ok(Shot { w: raw.w, h: raw.h, px, rect });
        }
        let mon = self.hypr.as_ref().map(|h| h.focused_monitor()).transpose()?;
        let mut wl = self.wl();
        wl.sync()?;
        let i = match &mon {
            Some((n, _)) => wl.st.outs.iter().position(|o| &o.name == n).context("the monitors changed")?,
            None => wl.last_out,
        };
        let mut shot = wl.screencopy(i)?;
        if let Some((_, r)) = mon {
            shot.rect = Rect::of(r);
            wl.st.outs[i].rect = shot.rect;
        }
        Ok(shot)
    }

    /// Whether screenshots show the mouse pointer. A game in a menu needs it.
    pub fn show_pointer(&self, on: bool) {
        self.wl().pointer = on;
    }

    pub fn active_window(&self) -> Window {
        if let Some(h) = &self.hypr {
            return match h.active_window() {
                Ok(Some((class, title, r))) => Window { class, title, rect: Some(Rect::of(r)) },
                _ => Window::default(),
            };
        }
        let mut wl = self.wl();
        let _ = wl.sync();
        wl.st
            .wins
            .iter()
            .find(|w| w.active)
            .map(|w| Window { class: w.app.clone(), title: w.title.clone(), rect: w.rect })
            .unwrap_or_default()
    }

    /// Brings a window to the front by app or title. False when there is none.
    pub fn focus(&self, name: &str) -> Result<bool> {
        if let Some(h) = &self.hypr {
            return h.focus(name);
        }
        let mut wl = self.wl();
        wl.sync()?;
        let n = name.to_lowercase();
        let hit = wl
            .st
            .wins
            .iter()
            .find(|w| w.app.to_lowercase().contains(&n))
            .or_else(|| wl.st.wins.iter().find(|w| w.title.to_lowercase().contains(&n)));
        let Some(w) = hit else { return Ok(false) };
        let active = pwm::State::Active as u32;
        w.wl.set_state(active, active);
        wl.sync()?;
        Ok(true)
    }

    /// Closes the focused window, or every window of an app. None when there is no such window,
    /// otherwise whether they are really gone: an app may ask about unsaved work first.
    pub fn close(&self, names: Option<&[String]>) -> Result<Option<bool>> {
        if let Some(h) = &self.hypr {
            return h.close(names);
        }
        if self.kind != Kind::Kde {
            bail!("closing windows needs Hyprland or KDE");
        }
        let fits = |w: &KWindow| names.map_or(w.active, |n| same_app(n, &w.app, &w.title));
        let ids: Vec<_> = {
            let mut wl = self.wl();
            wl.sync()?;
            let hit: Vec<_> = wl.st.wins.iter().filter(|w| fits(w)).map(|w| w.wl.clone()).collect();
            hit.iter().for_each(|w| w.close());
            wl.sync()?;
            hit
        };
        if ids.is_empty() {
            return Ok(None);
        }
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(60));
            let mut wl = self.wl();
            wl.sync()?;
            if !wl.st.wins.iter().any(|w| ids.contains(&w.wl)) {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    /// The real cursor position, where the desktop can tell us.
    pub fn real_cursor(&self) -> Option<(f64, f64)> {
        self.hypr.as_ref()?.cursor().ok()
    }

    pub fn cursor(&self) -> Option<(f64, f64)> {
        self.real_cursor().or(self.wl().pos)
    }

    pub fn move_to(&self, x: f64, y: f64) -> Result<()> {
        self.wl().move_to(x, y)
    }
    /// Moves the mouse by some distance, for games that hold the pointer.
    pub fn nudge(&self, dx: f64, dy: f64) -> Result<()> {
        self.wl().nudge(dx, dy)
    }
    /// Presses or lets go of one key by its evdev code.
    pub fn key(&self, code: u32, down: bool) -> Result<()> {
        self.wl().key(code, down)
    }
    pub fn button(&self, btn: u32, down: bool) -> Result<()> {
        self.wl().button(btn, down)
    }
    pub fn click(&self, btn: u32, times: u32) -> Result<()> {
        for i in 0..times {
            if i > 0 {
                sleep(70);
            }
            self.button(btn, true)?;
            sleep(35);
            self.button(btn, false)?;
        }
        Ok(())
    }
    /// Positive scrolls down, one unit per wheel notch.
    pub fn scroll(&self, notches: i32) -> Result<()> {
        for _ in 0..notches.abs() {
            self.wl().wheel(notches.signum())?;
            sleep(12);
        }
        Ok(())
    }
    pub fn release_all(&self) {
        let mut wl = self.wl();
        for b in std::mem::take(&mut wl.held) {
            let _ = wl.button(b, false);
        }
    }
    pub fn press(&self, c: &Chord) -> Result<()> {
        self.wl().press(c)
    }
    /// Types text, checking `stop` between characters.
    pub fn type_text(&self, text: &str, stop: &dyn Fn() -> bool) -> Result<()> {
        let chars: Vec<char> = text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
        for chunk in chars.chunks(Extras::capacity()) {
            let s: String = chunk.iter().collect();
            self.wl().prepare(&s)?;
            for c in chunk {
                if stop() {
                    bail!("stopped");
                }
                self.wl().char(*c)?;
            }
        }
        self.wl().sync()
    }

    pub fn describe(&self) -> String {
        let wl = self.wl();
        let outs: Vec<String> =
            wl.st.outs.iter().map(|o| format!("{} {}x{} at {},{}", o.name, o.rect.w, o.rect.h, o.rect.x, o.rect.y)).collect();
        let how = match (&self.hypr, self.kind) {
            (Some(h), _) if h.is_lua() => "Hyprland (Lua config)",
            (Some(_), _) => "Hyprland (classic config)",
            (_, Kind::Kde) => "KDE Plasma",
            _ => "wlr compositor",
        };
        format!("{how}: {}", outs.join("; "))
    }
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

impl Wl {
    fn sync(&mut self) -> Result<()> {
        self.q.roundtrip(&mut self.st).context("the Wayland connection was lost")?;
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.q.flush().context("the Wayland connection was lost")
    }
    fn ms(&self) -> u32 {
        self.t0.elapsed().as_millis() as u32
    }

    fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        if let Some(f) = &self.fake {
            f.pointer_motion_absolute(x, y);
        } else {
            let i = self
                .st
                .outs
                .iter()
                .position(|o| x >= o.rect.x && x < o.rect.x + o.rect.w && y >= o.rect.y && y < o.rect.y + o.rect.h)
                .context("that point is outside every monitor")?;
            self.last_out = i;
            let t = self.ms();
            let r = self.st.outs[i].rect;
            // Hundredths of a pixel keep the position exact on scaled monitors.
            let k = 100.0;
            let p = self.vptr(i)?;
            p.motion_absolute(t, ((x - r.x) * k) as u32, ((y - r.y) * k) as u32, (r.w * k) as u32, (r.h * k) as u32);
            p.frame();
        }
        self.pos = Some((x, y));
        self.flush()
    }

    fn vptr(&mut self, i: usize) -> Result<ZwlrVirtualPointerV1> {
        if let Some(p) = &self.st.outs[i].vptr {
            return Ok(p.clone());
        }
        let m = self.vptr.as_ref().context("no virtual pointer")?;
        let p = m.create_virtual_pointer_with_output(self.seat.as_ref(), Some(&self.st.outs[i].wl), &self.q.handle(), ());
        self.st.outs[i].vptr = Some(p.clone());
        Ok(p)
    }

    fn button(&mut self, btn: u32, down: bool) -> Result<()> {
        if let Some(f) = &self.fake {
            f.button(btn, down as u32);
        } else {
            let t = self.ms();
            let p = self.vptr(self.last_out)?;
            p.button(t, btn, if down { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released });
            p.frame();
        }
        self.held.retain(|b| *b != btn);
        if down {
            self.held.push(btn);
        }
        self.flush()
    }

    fn nudge(&mut self, dx: f64, dy: f64) -> Result<()> {
        if let Some(f) = &self.fake {
            f.pointer_motion(dx, dy);
        } else {
            let t = self.ms();
            let p = self.vptr(self.last_out)?;
            p.motion(t, dx, dy);
            p.frame();
        }
        self.flush()
    }

    fn key(&mut self, code: u32, down: bool) -> Result<()> {
        self.prepare("")?;
        if let Some(f) = &self.fake {
            f.keyboard_key(code, down as u32);
        } else if let Some(k) = &self.kbd {
            k.key(self.ms(), code, down as u32);
        }
        self.flush()
    }

    fn wheel(&mut self, dir: i32) -> Result<()> {
        if let Some(f) = &self.fake {
            f.axis(0, 15.0 * dir as f64);
        } else {
            let t = self.ms();
            let p = self.vptr(self.last_out)?;
            p.axis_source(wl_pointer::AxisSource::Wheel);
            p.axis_discrete(t, wl_pointer::Axis::VerticalScroll, 15.0 * dir as f64, dir);
            p.frame();
        }
        self.flush()
    }

    /// Uploads the keymap when it is new or needs more characters.
    fn prepare(&mut self, text: &str) -> Result<()> {
        if self.kbd.is_none() {
            return Ok(());
        }
        if self.extras.add(text) || !self.kbd_ready {
            let mut map = self.extras.keymap().into_bytes();
            map.push(0);
            let fd = memfd(map.len())?;
            unsafe { memmap2::MmapMut::map_mut(&fd)? }.copy_from_slice(&map);
            if let Some(k) = &self.kbd {
                k.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, fd.as_fd(), map.len() as u32);
            }
            self.kbd_ready = true;
            self.sync()?;
            // Clients compile the new keymap before they can read the next key.
            sleep(15);
        }
        Ok(())
    }

    fn char(&mut self, c: char) -> Result<()> {
        if let Some(f) = &self.fake {
            if f.version() >= 6 {
                f.keyboard_keysym(keysym(c), 1);
                f.keyboard_keysym(keysym(c), 0);
            } else {
                let (code, shift) = locate(c).with_context(|| format!("this KWin version cannot type {c:?}"))?;
                if shift {
                    f.keyboard_key(42, 1);
                }
                f.keyboard_key(code, 1);
                f.keyboard_key(code, 0);
                if shift {
                    f.keyboard_key(42, 0);
                }
            }
        } else {
            let (code, shift) = match locate(c) {
                Some(l) => l,
                None => (self.extras.code(c).with_context(|| format!("cannot type {c:?}"))?, false),
            };
            self.stroke(code, if shift { SHIFT } else { 0 });
        }
        self.flush()?;
        std::thread::sleep(Duration::from_micros(1500));
        Ok(())
    }

    fn stroke(&self, code: u32, mods: u32) {
        let (Some(k), t) = (&self.kbd, self.ms()) else { return };
        let held = MODS.iter().filter(|m| mods & m.2 != 0);
        // Shortcuts need real modifier keys; plain capitals only need the modifier state.
        let real = mods & !SHIFT != 0 || mods & CTRL != 0;
        if real {
            held.clone().for_each(|m| k.key(t, m.0, 1));
        }
        if mods != 0 {
            k.modifiers(mods, 0, 0, 0);
        }
        k.key(t, code, 1);
        k.key(t + 1, code, 0);
        if real {
            held.for_each(|m| k.key(t + 1, m.0, 0));
        }
        if mods != 0 {
            k.modifiers(0, 0, 0, 0);
        }
    }

    fn press(&mut self, c: &Chord) -> Result<()> {
        self.prepare("")?;
        if let Some(f) = &self.fake {
            let held: Vec<u32> = MODS.iter().filter(|m| c.mods & m.2 != 0).map(|m| m.0).collect();
            held.iter().for_each(|m| f.keyboard_key(*m, 1));
            match c.ch {
                // By character, so Ctrl+W is Ctrl+W on any keyboard layout.
                Some(ch) if f.version() >= 6 && c.mods & SHIFT == 0 => {
                    f.keyboard_keysym(keysym(ch), 1);
                    f.keyboard_keysym(keysym(ch), 0);
                }
                _ => {
                    f.keyboard_key(c.code, 1);
                    f.keyboard_key(c.code, 0);
                }
            }
            held.iter().rev().for_each(|m| f.keyboard_key(*m, 0));
        } else {
            self.stroke(c.code, c.mods);
        }
        self.sync()
    }

    fn screencopy(&mut self, i: usize) -> Result<Shot> {
        let qh = self.q.handle();
        let out = self.st.outs.get(i).context("no monitors")?;
        let rect = out.rect;
        self.st.frame = Frame::default();
        let frame = self.copy.as_ref().context("no screencopy")?.capture_output(i32::from(self.pointer), &out.wl, &qh, ());
        while !self.st.frame.ready_to_copy && self.st.frame.done.is_none() {
            self.q.blocking_dispatch(&mut self.st)?;
        }
        let spec = self.st.frame.spec.context("the compositor offered no readable screenshot format")?;
        let (format, w, h, stride) = spec;
        if self.pool.as_ref().is_none_or(|p| p.spec != spec) {
            if let Some(old) = self.pool.take() {
                old.buf.destroy();
            }
            let size = stride as usize * h as usize;
            let fd = memfd(size)?;
            let map = unsafe { memmap2::MmapMut::map_mut(&fd)? };
            let pool = self.shm.as_ref().context("no wl_shm")?.create_pool(fd.as_fd(), size as i32, &qh, ());
            let buf = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, &qh, ());
            pool.destroy();
            self.pool = Some(Shm { spec, map, buf });
        }
        let pool = self.pool.as_ref().context("no buffer")?;
        frame.copy(&pool.buf);
        while self.st.frame.done.is_none() {
            self.q.blocking_dispatch(&mut self.st)?;
        }
        frame.destroy();
        if self.st.frame.done != Some(true) {
            bail!("the compositor refused the screenshot (is the screen locked or off?)");
        }
        let px = match format {
            wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888 => Px::Bgr,
            wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => Px::Rgb,
            wl_shm::Format::Xrgb2101010 | wl_shm::Format::Argb2101010 => Px::Bgr10,
            _ => Px::Rgb10,
        };
        let px = pack(&pool.map, w as usize, h as usize, stride as usize, self.st.frame.flipped, px);
        Ok(Shot { w: w as usize, h: h as usize, px, rect })
    }
}

#[derive(Clone, Copy)]
enum Px {
    Bgr,
    Rgb,
    Bgr10,
    Rgb10,
}

fn pack(src: &[u8], w: usize, h: usize, stride: usize, flip: bool, px: Px) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    for (y, row) in out.chunks_exact_mut(w * 4).enumerate() {
        let sy = if flip { h - 1 - y } else { y };
        let s = &src[sy * stride..sy * stride + w * 4];
        match px {
            Px::Bgr => row.copy_from_slice(s),
            _ => {
                for (d, s) in row.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                    let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                    let ten = |sh: u32| ((v >> (sh + 2)) & 0xff) as u8;
                    let c = match px {
                        Px::Rgb => [s[2], s[1], s[0]],
                        Px::Bgr10 => [ten(0), ten(10), ten(20)],
                        _ => [ten(20), ten(10), ten(0)],
                    };
                    d[..3].copy_from_slice(&c);
                }
            }
        }
    }
    out
}

pub fn memfd(size: usize) -> Result<std::fs::File> {
    let fd = unsafe { libc::memfd_create(c"sky-crash".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        bail!("memfd: {}", std::io::Error::last_os_error());
    }
    let f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    f.set_len(size as u64)?;
    Ok(f)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_output::WlOutput, usize> for St {
    fn event(st: &mut Self, _: &wl_output::WlOutput, e: wl_output::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let (wl_output::Event::Name { name }, Some(o)) = (e, st.outs.get_mut(*i)) {
            o.name = name;
        }
    }
}
impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for St {
    fn event(st: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, e: zxdg_output_v1::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = st.outs.get_mut(*i) else { return };
        match e {
            zxdg_output_v1::Event::LogicalPosition { x, y } => (o.rect.x, o.rect.y) = (x as f64, y as f64),
            zxdg_output_v1::Event::LogicalSize { width, height } => (o.rect.w, o.rect.h) = (width as f64, height as f64),
            _ => {}
        }
    }
}
impl Dispatch<scf::ZwlrScreencopyFrameV1, ()> for St {
    fn event(st: &mut Self, _: &scf::ZwlrScreencopyFrameV1, e: scf::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_shm::Format as F;
        let f = &mut st.frame;
        match e {
            scf::Event::Buffer { format: WEnum::Value(fmt), width, height, stride } => {
                let known = matches!(
                    fmt,
                    F::Xrgb8888 | F::Argb8888 | F::Xbgr8888 | F::Abgr8888 | F::Xrgb2101010 | F::Argb2101010 | F::Xbgr2101010 | F::Abgr2101010
                );
                if known && f.spec.is_none() {
                    f.spec = Some((fmt, width, height, stride));
                }
            }
            scf::Event::BufferDone => f.ready_to_copy = true,
            scf::Event::Flags { flags: WEnum::Value(v) } => f.flipped = v.contains(scf::Flags::YInvert),
            scf::Event::Ready { .. } => f.done = Some(true),
            scf::Event::Failed => f.done = Some(false),
            _ => {}
        }
    }
}
impl Dispatch<pwm::OrgKdePlasmaWindowManagement, ()> for St {
    fn event(st: &mut Self, m: &pwm::OrgKdePlasmaWindowManagement, e: pwm::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let pwm::Event::WindowWithUuid { uuid, .. } = e {
            let wl = m.get_window_by_uuid(uuid, qh, ());
            st.wins.push(KWindow { wl, title: String::new(), app: String::new(), active: false, rect: None });
        }
    }
    event_created_child!(St, pwm::OrgKdePlasmaWindowManagement, []);
}
impl Dispatch<pw::OrgKdePlasmaWindow, ()> for St {
    fn event(st: &mut Self, p: &pw::OrgKdePlasmaWindow, e: pw::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let pw::Event::Unmapped = e {
            st.wins.retain(|w| w.wl != *p);
            p.destroy();
            return;
        }
        let Some(w) = st.wins.iter_mut().find(|w| w.wl == *p) else { return };
        match e {
            pw::Event::TitleChanged { title } => w.title = title,
            pw::Event::AppIdChanged { app_id } => w.app = app_id,
            pw::Event::StateChanged { flags } => w.active = flags & pwm::State::Active as u32 != 0,
            pw::Event::Geometry { x, y, width, height } => {
                w.rect = Some(Rect { x: x as f64, y: y as f64, w: width as f64, h: height as f64 })
            }
            _ => {}
        }
    }
    event_created_child!(St, pw::OrgKdePlasmaWindow, []);
}
delegate_noop!(St: ignore wl_seat::WlSeat);
delegate_noop!(St: ignore wl_shm::WlShm);
delegate_noop!(St: ignore wl_buffer::WlBuffer);
delegate_noop!(St: wl_shm_pool::WlShmPool);
delegate_noop!(St: zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(St: ZwlrScreencopyManagerV1);
delegate_noop!(St: ZwlrVirtualPointerManagerV1);
delegate_noop!(St: ZwlrVirtualPointerV1);
delegate_noop!(St: ZwpVirtualKeyboardManagerV1);
delegate_noop!(St: ZwpVirtualKeyboardV1);
delegate_noop!(St: OrgKdeKwinFakeInput);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_reads_every_format() {
        let red10 = (0x3ffu32 << 20).to_le_bytes();
        assert_eq!(&pack(&red10, 1, 1, 4, false, Px::Bgr10)[..3], &[0, 0, 255]);
        assert_eq!(&pack(&[255, 0, 0, 0], 1, 1, 4, false, Px::Rgb)[..3], &[0, 0, 255]);
        let two = [1, 1, 1, 0, 9, 9, 9, 9, 2, 2, 2, 0, 9, 9, 9, 9];
        assert_eq!(pack(&two, 1, 2, 8, true, Px::Bgr), [2, 2, 2, 0, 1, 1, 1, 0]);
    }

    #[test]
    fn mask_covers_only_the_hud() {
        let rect = Rect { x: 100.0, y: 0.0, w: 10.0, h: 10.0 };
        let mut s = Shot { w: 20, h: 20, px: vec![0; 1600], rect };
        s.mask(&Rect { x: 105.0, y: 5.0, w: 50.0, h: 1.0 });
        assert_eq!(s.px.iter().filter(|p| **p == 0x60).count(), 10 * 2 * 4);
        s.mask(&Rect { x: 0.0, y: 0.0, w: 50.0, h: 50.0 });
        assert_eq!(s.px.iter().filter(|p| **p == 0x60).count(), 80);
    }
}
