//! The on-screen HUD: a small click-through pill drawn on the overlay layer.

use crate::config::{Edge, Hud as Cfg};
use crate::desk::{memfd, Rect};
use anyhow::{Context, Result};
use fontdue::Font;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1 as xom, zxdg_output_v1 as xo};
use wayland_protocols_hyprland::global_shortcuts::v1::client::{
    hyprland_global_shortcut_v1 as hs, hyprland_global_shortcuts_manager_v1::HyprlandGlobalShortcutsManagerV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1 as ls, zwlr_layer_surface_v1 as lsf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Idle,
    Listening,
    Thinking,
    Acting,
    Confirm,
    Done,
    Failed,
}

#[derive(Default)]
struct State {
    mode: Mode,
    title: String,
    detail: String,
    levels: [f32; 5],
    since: Option<Instant>,
    took: Option<Duration>,
    hidden: bool,
    rev: u64,
    /// Where the pill is on the desktop, for masking it out of screenshots.
    rect: Option<Rect>,
    quit: bool,
    /// At the top for now, whatever the settings say.
    top: bool,
}

#[derive(Clone)]
pub struct Hud {
    st: Arc<Mutex<State>>,
    wake: Arc<OwnedFd>,
}

/// Called with a hotkey id and whether it went down.
pub type OnKey = Arc<dyn Fn(&str, bool) + Send + Sync>;

impl Hud {
    /// Starts the HUD thread, which also receives Hyprland's global shortcuts.
    pub fn start(cfg: Cfg, hint: String, keys: Vec<(String, String)>, on_key: OnKey) -> Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        anyhow::ensure!(fd >= 0, "eventfd failed");
        let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
        let hud = Self { st: Arc::default(), wake };
        let mut ui = Ui::open(cfg, hint, keys, on_key, hud.clone())?;
        std::thread::Builder::new().name("hud".into()).spawn(move || {
            if let Err(e) = ui.run() {
                // The desktop is gone; without it there is nothing left to control.
                eprintln!("the desktop session ended: {e:#}");
                std::process::exit(1);
            }
        })?;
        Ok(hud)
    }

    fn edit(&self, f: impl FnOnce(&mut State)) {
        {
            let mut s = self.lock();
            f(&mut s);
            s.rev += 1;
        }
        let one = 1u64;
        unsafe { libc::write(self.wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn show(&self, mode: Mode, title: &str, detail: &str) {
        self.edit(|s| {
            let busy = |m| matches!(m, Mode::Thinking | Mode::Acting | Mode::Confirm);
            if busy(mode) && !busy(s.mode) {
                (s.since, s.took) = (Some(Instant::now()), None);
            } else if !busy(mode) && busy(s.mode) {
                s.took = s.since.map(|t| t.elapsed());
            } else if !busy(mode) {
                (s.since, s.took) = (None, None);
            }
            (s.mode, s.title, s.detail) = (mode, title.into(), detail.into());
            if mode == Mode::Listening {
                s.levels = [0.0; 5];
            }
        });
    }
    pub fn level(&self, rms: f64) {
        self.edit(|s| {
            s.levels.rotate_left(1);
            s.levels[4] = (((rms.max(1.0)).log10() - 1.6) / 2.0).clamp(0.0, 1.0) as f32;
        });
    }
    pub fn toggle(&self) -> bool {
        self.edit(|s| s.hidden = !s.hidden);
        !self.lock().hidden
    }
    /// Out of the way of a game's own bar at the bottom of the screen.
    pub fn on_top(&self, top: bool) {
        self.edit(|s| s.top = top);
    }
    pub fn visible(&self) -> bool {
        !self.lock().hidden
    }
    pub fn rect(&self) -> Option<Rect> {
        self.lock().rect
    }
    pub fn text(&self) -> (String, String, String) {
        let s = self.lock();
        (format!("{:?}", s.mode).to_lowercase(), s.title.clone(), s.detail.clone())
    }
    pub fn quit(&self) {
        self.edit(|s| s.quit = true);
    }
}

struct Out {
    wl: wl_output::WlOutput,
    rect: Rect,
}

struct Surf {
    wl: wl_surface::WlSurface,
    layer: lsf::ZwlrLayerSurfaceV1,
    size: (u32, u32),
    ready: bool,
    top: bool,
}

struct W {
    outs: Vec<Out>,
    surf: Option<Surf>,
    on: Option<usize>,
    on_key: OnKey,
    /// Buffers the compositor has finished with.
    free: Vec<usize>,
    closed: bool,
}

struct Buf {
    wl: wl_buffer::WlBuffer,
    map: memmap2::MmapMut,
    size: (u32, u32),
}

struct Ui {
    cfg: Cfg,
    hint: String,
    hud: Hud,
    q: EventQueue<W>,
    w: W,
    comp: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    shell: Option<ls::ZwlrLayerShellV1>,
    bufs: Vec<Buf>,
    pen: Option<Pen>,
}

/// Drawn at twice the size, so it stays sharp on scaled monitors.
const SCALE: u32 = 2;
/// While a command runs the pill keeps one size, low on the screen. The models then see the same
/// picture from the first word to the last step, and as little as possible is covered.
const RUN: (f32, f32) = (460.0, 30.0);
const DONE_FOR: Duration = Duration::from_secs(4);

impl Ui {
    fn open(cfg: Cfg, hint: String, keys: Vec<(String, String)>, on_key: OnKey, hud: Hud) -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (g, q) = registry_queue_init::<W>(&conn)?;
        let qh = q.handle();
        let mut w = W { outs: vec![], surf: None, on: None, on_key, free: vec![], closed: false };
        let xdg: Option<xom::ZxdgOutputManagerV1> = g.bind(&qh, 2..=3, ()).ok();
        for o in g.contents().clone_list().iter().filter(|g| g.interface == "wl_output") {
            let i = w.outs.len();
            let wl: wl_output::WlOutput = g.registry().bind(o.name, o.version.min(4), &qh, ());
            if let Some(x) = &xdg {
                x.get_xdg_output(&wl, &qh, i);
            }
            w.outs.push(Out { wl, rect: Rect::default() });
        }
        if let Ok(m) = g.bind::<HyprlandGlobalShortcutsManagerV1, _, _>(&qh, 1..=1, ()) {
            for (id, label) in keys {
                m.register_shortcut(id.clone(), "sky-crash".into(), label, String::new(), &qh, id);
            }
        }
        let pen = if cfg.enabled { Some(Pen::load(&cfg.font)?) } else { None };
        let mut ui = Self {
            hint,
            hud,
            comp: g.bind(&qh, 4..=6, ())?,
            shm: g.bind(&qh, 1..=1, ())?,
            shell: g.bind(&qh, 1..=4, ()).ok(),
            bufs: vec![],
            pen,
            cfg,
            q,
            w,
        };
        ui.q.roundtrip(&mut ui.w)?;
        ui.q.roundtrip(&mut ui.w)?;
        Ok(ui)
    }

    fn run(&mut self) -> Result<()> {
        let mut drawn = u64::MAX;
        loop {
            let (rev, quit, wait) = {
                let mut s = self.hud.lock();
                let over = matches!(s.mode, Mode::Done | Mode::Failed);
                let mut wait = match s.mode {
                    Mode::Thinking | Mode::Acting | Mode::Confirm => 100,
                    _ => -1,
                };
                if over {
                    // Longer texts stay longer.
                    let stay = DONE_FOR + Duration::from_millis(35 * s.title.len() as u64);
                    let age = s.since.map_or(Duration::ZERO, |t| t.elapsed().saturating_sub(s.took.unwrap_or_default()));
                    if age >= stay {
                        (s.mode, s.since, s.took) = (Mode::Idle, None, None);
                        s.rev += 1;
                    } else {
                        s.since.get_or_insert_with(Instant::now);
                        wait = (stay - age).as_millis() as i32 + 1;
                    }
                }
                (s.rev, s.quit, wait)
            };
            if quit {
                if let Some(s) = self.w.surf.take() {
                    s.layer.destroy();
                    s.wl.destroy();
                }
                self.q.roundtrip(&mut self.w)?;
                return Ok(());
            }
            if (rev != drawn || wait == 100) && self.draw()? {
                drawn = rev;
            }
            self.poll(if rev != drawn && wait < 0 { 100 } else { wait })?;
        }
    }

    fn poll(&mut self, wait: i32) -> Result<()> {
        self.q.flush()?;
        if self.q.dispatch_pending(&mut self.w)? > 0 {
            return Ok(());
        }
        let Some(guard) = self.q.prepare_read() else { return Ok(()) };
        let mut p = [
            libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.hud.wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        unsafe { libc::poll(p.as_mut_ptr(), 2, wait) };
        if p[0].revents != 0 {
            match guard.read() {
                // Woken with nothing to read, which is normal.
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                r => {
                    r?;
                }
            }
        }
        if p[1].revents != 0 {
            let mut n = 0u64;
            unsafe { libc::read(self.hud.wake.as_raw_fd(), (&mut n as *mut u64).cast(), 8) };
        }
        self.q.dispatch_pending(&mut self.w)?;
        Ok(())
    }

    fn unmap(&mut self) {
        if let Some(s) = self.w.surf.take() {
            s.layer.destroy();
            s.wl.destroy();
        }
        // A surface that is gone may never give its buffers back.
        self.bufs.drain(..).for_each(|b| b.wl.destroy());
        self.w.free.clear();
        self.w.on = None;
        self.hud.lock().rect = None;
    }

    /// Draws the current state. False when the compositor is not ready for it yet.
    fn draw(&mut self) -> Result<bool> {
        let Some(shell) = self.shell.clone().filter(|_| self.cfg.enabled) else { return Ok(true) };
        if std::mem::take(&mut self.w.closed) {
            self.unmap();
        }
        let look = {
            let s = self.hud.lock();
            // Questions show even when the HUD is hidden: they need an answer.
            let shown = (!s.hidden && (s.mode != Mode::Idle || self.cfg.show_idle)) || s.mode == Mode::Confirm;
            shown.then(|| Look {
                mode: s.mode,
                title: if s.mode == Mode::Idle { self.hint.clone() } else { s.title.clone() },
                detail: s.detail.clone(),
                levels: s.levels,
                secs: match s.mode {
                    Mode::Thinking | Mode::Acting | Mode::Confirm => s.since.map(|t| t.elapsed()),
                    _ => s.took,
                }
                .map(|d| d.as_secs_f32()),
                phase: s.since.map_or(0.0, |t| t.elapsed().as_secs_f32()),
            })
        };
        let Some(look) = look else {
            self.unmap();
            return Ok(true);
        };
        let top = self.cfg.position == Edge::Top || self.hud.lock().top;
        let Some(pen) = &self.pen else { return Ok(true) };
        let pic = pen.paint(&look);
        let size = (pic.width() / SCALE, pic.height() / SCALE);
        let qh = self.q.handle();
        let surf = match &mut self.w.surf {
            Some(s) => s,
            None => {
                let wl = self.comp.create_surface(&qh, ());
                // No output given: it opens on the monitor in use.
                let layer = shell.get_layer_surface(&wl, None, ls::Layer::Overlay, "sky-crash".into(), &qh, ());
                layer.set_anchor(if top { lsf::Anchor::Top } else { lsf::Anchor::Bottom });
                layer.set_margin(self.cfg.margin, 0, self.cfg.margin, 0);
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(lsf::KeyboardInteractivity::None);
                // An empty input region: every click goes to the window below.
                let none = self.comp.create_region(&qh, ());
                wl.set_input_region(Some(&none));
                none.destroy();
                wl.set_buffer_scale(SCALE as i32);
                self.w.surf.insert(Surf { wl, layer, size: (0, 0), ready: false, top })
            }
        };
        if surf.top != top {
            surf.layer.set_anchor(if top { lsf::Anchor::Top } else { lsf::Anchor::Bottom });
            surf.top = top;
        }
        if surf.size != size {
            surf.layer.set_size(size.0, size.1);
            surf.size = size;
        }
        if !surf.ready {
            surf.wl.commit();
            self.q.roundtrip(&mut self.w)?;
            if !self.w.surf.as_ref().is_some_and(|s| s.ready) {
                return Ok(false);
            }
        }
        let Some(i) = self.buffer((pic.width(), pic.height()))? else { return Ok(false) };
        for (d, s) in self.bufs[i].map.chunks_exact_mut(4).zip(pic.data().chunks_exact(4)) {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }
        let Some(s) = &self.w.surf else { return Ok(false) };
        s.wl.attach(Some(&self.bufs[i].wl), 0, 0);
        s.wl.damage_buffer(0, 0, i32::MAX, i32::MAX);
        s.wl.commit();
        self.q.roundtrip(&mut self.w)?;
        let out = self.w.outs.get(self.w.on.unwrap_or(0)).map(|o| o.rect);
        self.hud.lock().rect = out.map(|o| {
            // Always at least the running size, so masking does not depend on what is showing.
            let (w, h) = ((size.0 as f64).max(RUN.0 as f64), (size.1 as f64).max(RUN.1 as f64));
            let m = self.cfg.margin as f64;
            let y = if top { o.y + m } else { o.y + o.h - m - h };
            // A few pixels extra for rounding on scaled monitors.
            Rect { x: o.x + (o.w - w) / 2.0 - 2.0, y: y - 2.0, w: w + 4.0, h: h + 4.0 }
        });
        Ok(true)
    }

    fn buffer(&mut self, size: (u32, u32)) -> Result<Option<usize>> {
        let slot = match self.w.free.pop() {
            Some(i) => i,
            None if self.bufs.len() < 3 => self.bufs.len(),
            None => return Ok(None),
        };
        if self.bufs.get(slot).is_some_and(|b| b.size == size) {
            return Ok(Some(slot));
        }
        let qh = self.q.handle();
        let bytes = (size.0 * size.1 * 4) as usize;
        let fd = memfd(bytes)?;
        let map = unsafe { memmap2::MmapMut::map_mut(&fd)? };
        let pool = self.shm.create_pool(fd.as_fd(), bytes as i32, &qh, ());
        let wl = pool.create_buffer(0, size.0 as i32, size.1 as i32, (size.0 * 4) as i32, wl_shm::Format::Argb8888, &qh, slot);
        pool.destroy();
        let b = Buf { wl, map, size };
        if slot < self.bufs.len() {
            std::mem::replace(&mut self.bufs[slot], b).wl.destroy();
        } else {
            self.bufs.push(b);
        }
        Ok(Some(slot))
    }
}

struct Look {
    mode: Mode,
    title: String,
    detail: String,
    levels: [f32; 5],
    secs: Option<f32>,
    phase: f32,
}

struct Pen {
    font: Font,
}

impl Pen {
    fn load(family: &str) -> Result<Self> {
        let out = std::process::Command::new("fc-match")
            .args(["-f", "%{file}", &format!("{family}:medium")])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let known = [
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ];
        let font = std::iter::once(out.as_str())
            .chain(known)
            .filter_map(|p| std::fs::read(p).ok())
            .find_map(|b| Font::from_bytes(b, fontdue::FontSettings::default()).ok())
            .context("no usable font for the HUD; install one such as noto-fonts or set hud.font")?;
        Ok(Self { font })
    }

    fn width(&self, s: &str, px: f32) -> f32 {
        s.chars().map(|c| self.font.metrics(c, px).advance_width).sum()
    }

    fn fit(&self, s: &str, px: f32, max: f32) -> String {
        if self.width(s, px) <= max {
            return s.into();
        }
        let mut out: String = s.into();
        while !out.is_empty() && self.width(&out, px) + self.width("…", px) > max {
            out.pop();
        }
        out.trim_end().to_string() + "…"
    }

    /// Breaks text into at most `rows` lines.
    fn wrap(&self, s: &str, px: f32, max: f32, rows: usize) -> Vec<String> {
        let mut out = vec![String::new()];
        for w in s.split_whitespace() {
            let line = out.last_mut().expect("never empty");
            let next = if line.is_empty() { w.to_string() } else { format!("{line} {w}") };
            if line.is_empty() || self.width(&next, px) <= max {
                *line = next;
            } else {
                out.push(w.into());
            }
        }
        if out.len() > rows {
            let rest = out.split_off(rows - 1).join(" ");
            out.push(rest);
        }
        out.iter().map(|l| self.fit(l, px, max)).collect()
    }

    fn text(&self, p: &mut Pixmap, s: &str, x: f32, base: f32, px: f32, c: [u8; 3]) {
        let mut x = x;
        let (w, h) = (p.width() as i32, p.height() as i32);
        for ch in s.chars() {
            let (m, bits) = self.font.rasterize(ch, px);
            let (ox, oy) = ((x + m.xmin as f32).round() as i32, (base - m.height as f32 - m.ymin as f32).round() as i32);
            for (i, a) in bits.iter().enumerate().filter(|(_, a)| **a > 0) {
                let (gx, gy) = (ox + (i % m.width) as i32, oy + (i / m.width) as i32);
                if gx < 0 || gy < 0 || gx >= w || gy >= h {
                    continue;
                }
                let d = &mut p.data_mut()[((gy * w + gx) * 4) as usize..][..4];
                let a = *a as u32;
                for k in 0..3 {
                    d[k] = ((c[k] as u32 * a + d[k] as u32 * (255 - a)) / 255) as u8;
                }
                d[3] = (a + d[3] as u32 * (255 - a) / 255) as u8;
            }
            x += m.advance_width;
        }
    }

    fn paint(&self, l: &Look) -> Pixmap {
        let k = SCALE as f32;
        let idle = l.mode == Mode::Idle;
        let run = matches!(l.mode, Mode::Listening | Mode::Thinking | Mode::Acting);
        let (big, small) = if idle { (12.0 * k, 11.0 * k) } else if run { (13.5 * k, 12.0 * k) } else { (15.0 * k, 12.0 * k) };
        let pad = if idle { 12.0 * k } else if run { 14.0 * k } else { 18.0 * k };
        let time = l.secs.map(|s| format!("{s:.1} s")).unwrap_or_default();
        let time_w = if time.is_empty() { 0.0 } else { self.width("00.0 s", small) + 14.0 * k };
        let mark = if l.mode == Mode::Listening { 34.0 * k } else if idle { 16.0 * k } else { 22.0 * k };
        let max = if run { RUN.0 * k - pad * 2.0 - mark - time_w } else { 560.0 * k };
        let rows = if idle || run { 1 } else { 4 };
        // One line while running: the step in progress, or the words that were heard.
        let head = if run && !l.detail.is_empty() { &l.detail } else { &l.title };
        let title = self.wrap(head, big, max, rows);
        let detail = if l.detail.is_empty() || idle || run { String::new() } else { self.fit(&l.detail, small, max) };
        let tw = title.iter().map(|t| self.width(t, big)).fold(self.width(&detail, small), f32::max);
        let line = big * 1.35;
        let text_h = line * title.len() as f32 + if detail.is_empty() { 0.0 } else { small * 1.45 };
        let (w, h) = if run {
            (RUN.0 * k, RUN.1 * k)
        } else {
            (pad * 2.0 + mark + tw + time_w, (text_h + if idle { 10.0 * k } else { 20.0 * k }).ceil())
        };
        let (w, h) = ((w as u32).next_multiple_of(SCALE), (h as u32).next_multiple_of(SCALE));
        let mut p = Pixmap::new(w.max(8), h.max(8)).expect("size is never zero");
        let (wf, hf) = (w as f32, h as f32);
        let r = (hf / 2.0).min(22.0 * k);
        fill(&mut p, 0.0, 0.0, wf, hf, r, [255, 255, 255], if idle { 22 } else { 36 });
        let b = k * 0.75;
        // Replace, not blend, so the border stays a thin line.
        punch(&mut p, b, b, wf - 2.0 * b, hf - 2.0 * b, r - b, [17, 19, 24], if idle { 185 } else { 238 });

        let accent = match l.mode {
            Mode::Idle => [130, 138, 152],
            Mode::Listening => [96, 165, 250],
            Mode::Thinking => [192, 150, 255],
            Mode::Acting => [74, 200, 200],
            Mode::Confirm => [250, 190, 80],
            Mode::Done => [92, 210, 130],
            Mode::Failed => [248, 113, 113],
        };
        let mid = hf / 2.0;
        if l.mode == Mode::Listening {
            for (i, v) in l.levels.iter().enumerate() {
                let bh = (4.0 + 14.0 * v) * k;
                fill(&mut p, pad + i as f32 * 5.0 * k, mid - bh / 2.0, 3.0 * k, bh, 1.5 * k, accent, 255);
            }
        } else {
            let busy = matches!(l.mode, Mode::Thinking | Mode::Acting);
            let d = if idle { 6.0 * k } else { 10.0 * k };
            let a = if busy { 150.0 + 105.0 * (l.phase * 5.0).sin() } else { 255.0 };
            fill(&mut p, pad, mid - d / 2.0, d, d, d / 2.0, accent, a as u8);
        }
        let x = pad + mark;
        let mut y = (hf - text_h) / 2.0 + big * 1.02;
        for t in &title {
            self.text(&mut p, t, x, y, big, if idle { [170, 176, 188] } else { [240, 242, 246] });
            y += line;
        }
        if !detail.is_empty() {
            self.text(&mut p, &detail, x, y - line + big * 0.25 + small * 1.3, small, [150, 157, 170]);
        }
        if !time.is_empty() {
            let tx = wf - pad - self.width(&time, small);
            self.text(&mut p, &time, tx, mid + small * 0.36, small, [130, 138, 152]);
        }
        p
    }
}

fn round(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    let c = r * 0.5523;
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - r + c, y, x + w, y + r - c, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - r + c, x + w - r + c, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + r - c, y + h, x, y + h - r + c, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + r - c, x + r - c, y, x + r, y);
    p.close();
    p.finish()
}

#[allow(clippy::too_many_arguments)]
fn shape(p: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: [u8; 3], a: u8, mode: tiny_skia::BlendMode) {
    let mut paint = Paint { anti_alias: true, blend_mode: mode, ..Paint::default() };
    paint.set_color(Color::from_rgba8(c[0], c[1], c[2], a));
    if let Some(path) = round(x, y, w, h, r) {
        p.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}
#[allow(clippy::too_many_arguments)]
fn fill(p: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: [u8; 3], a: u8) {
    shape(p, x, y, w, h, r, c, a, tiny_skia::BlendMode::SourceOver);
}
#[allow(clippy::too_many_arguments)]
fn punch(p: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: [u8; 3], a: u8) {
    shape(p, x, y, w, h, r, c, a, tiny_skia::BlendMode::Source);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for W {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<xo::ZxdgOutputV1, usize> for W {
    fn event(w: &mut Self, _: &xo::ZxdgOutputV1, e: xo::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let Some(o) = w.outs.get_mut(*i) else { return };
        match e {
            xo::Event::LogicalPosition { x, y } => (o.rect.x, o.rect.y) = (x as f64, y as f64),
            xo::Event::LogicalSize { width, height } => (o.rect.w, o.rect.h) = (width as f64, height as f64),
            _ => {}
        }
    }
}
impl Dispatch<wl_surface::WlSurface, ()> for W {
    fn event(w: &mut Self, s: &wl_surface::WlSurface, e: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_surface::Event::Enter { output } = e {
            if w.surf.as_ref().is_some_and(|x| x.wl == *s) {
                w.on = w.outs.iter().position(|o| o.wl.id() == output.id());
            }
        }
    }
}
impl Dispatch<lsf::ZwlrLayerSurfaceV1, ()> for W {
    fn event(w: &mut Self, l: &lsf::ZwlrLayerSurfaceV1, e: lsf::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let mine = w.surf.as_ref().is_some_and(|x| x.layer == *l);
        match e {
            lsf::Event::Configure { serial, .. } => {
                l.ack_configure(serial);
                if let Some(s) = w.surf.as_mut().filter(|_| mine) {
                    s.ready = true;
                }
            }
            lsf::Event::Closed if mine => w.closed = true,
            _ => {}
        }
    }
}
impl Dispatch<wl_buffer::WlBuffer, usize> for W {
    fn event(w: &mut Self, _: &wl_buffer::WlBuffer, e: wl_buffer::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            if !w.free.contains(i) {
                w.free.push(*i);
            }
        }
    }
}
impl Dispatch<hs::HyprlandGlobalShortcutV1, String> for W {
    fn event(w: &mut Self, _: &hs::HyprlandGlobalShortcutV1, e: hs::Event, id: &String, _: &Connection, _: &QueueHandle<Self>) {
        match e {
            hs::Event::Pressed { .. } => (w.on_key)(id, true),
            hs::Event::Released { .. } => (w.on_key)(id, false),
            _ => {}
        }
    }
}
delegate_noop!(W: ignore wl_output::WlOutput);
delegate_noop!(W: ignore wl_shm::WlShm);
delegate_noop!(W: wl_compositor::WlCompositor);
delegate_noop!(W: wl_region::WlRegion);
delegate_noop!(W: wl_shm_pool::WlShmPool);
delegate_noop!(W: xom::ZxdgOutputManagerV1);
delegate_noop!(W: ls::ZwlrLayerShellV1);
delegate_noop!(W: HyprlandGlobalShortcutsManagerV1);
