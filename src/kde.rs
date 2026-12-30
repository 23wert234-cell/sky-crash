//! KDE Plasma: screenshots through KWin and hotkeys through KGlobalAccel.

use crate::keys::Chord;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{Fd, OwnedValue, Value};
use zbus::MatchRule;

pub struct Raw {
    pub w: usize,
    pub h: usize,
    pub stride: usize,
    /// Red and blue are swapped compared with BGRX.
    pub rgb_order: bool,
    pub data: Vec<u8>,
    pub screen: Option<String>,
}

/// Captures the active screen. KWin leaves our own HUD out of the picture.
pub fn capture(bus: &Connection) -> Result<Raw> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        bail!("pipe: {}", std::io::Error::last_os_error());
    }
    let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    unsafe { libc::fcntl(fds[0], libc::F_SETPIPE_SZ, 1 << 20) };
    let opts: HashMap<&str, Value> = HashMap::from([
        ("include-cursor", Value::from(false)),
        ("native-resolution", Value::from(true)),
        ("hide-caller-windows", Value::from(true)),
    ]);
    let reply = bus
        .call_method(
            Some("org.kde.KWin"),
            "/org/kde/KWin/ScreenShot2",
            Some("org.kde.KWin.ScreenShot2"),
            "CaptureActiveScreen",
            &(opts, Fd::from(&wr)),
        )
        .map_err(|e| {
            if e.to_string().contains("NoAuthorized") {
                anyhow::anyhow!("KWin refused the screenshot. Run install.sh, which installs the desktop file that grants it")
            } else {
                anyhow::anyhow!("KWin screenshot: {e}")
            }
        })?;
    drop(wr);
    let body = reply.body();
    let meta: HashMap<String, OwnedValue> = body.deserialize()?;
    let num = |k: &str| -> Result<u32> { u32::try_from(meta.get(k).with_context(|| format!("KWin sent no {k}"))?).map_err(Into::into) };
    let (w, h, stride, format) = (num("width")? as usize, num("height")? as usize, num("stride")? as usize, num("format")?);
    let rgb_order = match format {
        4..=6 => false,
        16..=18 => true,
        f => bail!("KWin sent an image format this version does not read (QImage format {f})"),
    };
    let mut data = Vec::with_capacity(stride * h);
    std::fs::File::from(rd).take((stride * h) as u64).read_to_end(&mut data)?;
    if data.len() < stride * h {
        bail!("KWin's screenshot was cut short");
    }
    let screen = meta.get("screen").and_then(|v| <&str>::try_from(v).ok()).map(String::from);
    Ok(Raw { w, h, stride, rgb_order, data, screen })
}

/// Registers hotkeys and calls `on(id, pressed)`. Blocks for as long as the session lives.
/// A shortcut the user changed in System Settings keeps the user's keys.
pub fn hotkeys(keys: &[(String, String, Chord)], on: impl Fn(&str, bool), warn: impl Fn(String)) -> Result<()> {
    const DEST: Option<&str> = Some("org.kde.kglobalaccel");
    const IFACE: Option<&str> = Some("org.kde.KGlobalAccel");
    let bus = Connection::session()?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.kde.kglobalaccel.Component")?
        .path("/component/sky_crash")?
        .build();
    let mut signals = MessageIterator::for_match_rule(rule, &bus, Some(64))?;
    for (id, label, chord) in keys {
        let action = vec!["sky-crash", id.as_str(), "Sky Crash", label.as_str()];
        bus.call_method(DEST, "/kglobalaccel", IFACE, "doRegister", &(&action,))?;
        // 8 records the default for System Settings; 2 activates it, keeping any saved change.
        for flags in [8u32, 2] {
            let got = bus.call_method(DEST, "/kglobalaccel", IFACE, "setShortcut", &(&action, vec![chord.qt()], flags))?;
            if flags == 2 {
                let set: Vec<i32> = got.body().deserialize()?;
                if set.iter().all(|k| *k == 0) {
                    warn(format!("the {id} hotkey is taken; set one in System Settings > Shortcuts > Sky Crash"));
                }
            }
        }
    }
    for msg in &mut signals {
        let msg = msg?;
        let header = msg.header();
        let pressed = match header.member().map(|m| m.as_str()) {
            Some("globalShortcutPressed") => true,
            Some("globalShortcutReleased") => false,
            _ => continue,
        };
        if let Ok((_, id, _)) = msg.body().deserialize::<(String, String, i64)>() {
            on(&id, pressed);
        }
    }
    bail!("the session bus closed")
}
