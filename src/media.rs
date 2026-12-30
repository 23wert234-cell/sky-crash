//! Playing media, controlled over MPRIS: browsers, Spotify, VLC, mpv and most other players.
//! It works on the player itself, so nothing on the screen has to be found or clicked.

use anyhow::Result;
use std::time::Duration;
use zbus::blocking::{connection::Builder, Connection};

const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";

fn status(bus: &Connection, name: &str) -> Option<String> {
    let r = bus.call_method(Some(name), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(PLAYER, "PlaybackStatus")).ok()?;
    let v: zbus::zvariant::OwnedValue = r.body().deserialize().ok()?;
    String::try_from(v).ok()
}

fn open() -> Result<(Connection, Vec<String>)> {
    // A player that hangs must not hang us.
    let bus = Builder::session()?.method_timeout(Duration::from_millis(700)).build()?;
    let r = bus.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &())?;
    let mut names: Vec<String> = r.body().deserialize()?;
    names.retain(|n| n.starts_with("org.mpris.MediaPlayer2.") && !n.ends_with(".playerctld"));
    Ok((bus, names))
}

/// Whether the video or song this window is titled after is playing. A paused one is started.
pub fn plays(window: &str) -> bool {
    let Ok((bus, names)) = open() else { return false };
    names.iter().any(|n| {
        let title = || -> Option<String> {
            let r = bus.call_method(Some(n.as_str()), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(PLAYER, "Metadata")).ok()?;
            let v: zbus::zvariant::OwnedValue = r.body().deserialize().ok()?;
            let mut m = std::collections::HashMap::<String, zbus::zvariant::OwnedValue>::try_from(v).ok()?;
            String::try_from(m.remove("xesam:title")?).ok()
        };
        let clean = |s: &str| crate::apps::clean(s);
        // Music that was already on says nothing about this window.
        if !title().is_some_and(|t| clean(&t).len() > 2 && clean(window).contains(&clean(&t))) {
            return false;
        }
        match status(&bus, n).as_deref() {
            Some("Playing") => true,
            Some("Paused") => bus.call_method(Some(n.as_str()), PATH, Some(PLAYER), "Play", &()).is_ok(),
            _ => false,
        }
    })
}

/// Sends Play, Pause, Next or Previous to the player it fits best. False when there is none.
pub fn control(method: &str) -> Result<bool> {
    let (bus, names) = open()?;
    let found: Vec<(&String, String)> = names.iter().filter_map(|n| status(&bus, n).map(|s| (n, s))).collect();
    let is = |s: &str| found.iter().find(|p| p.1 == s);
    let pick = if method == "Play" { is("Paused").or(is("Stopped")).or(is("Playing")) } else { is("Playing").or(is("Paused").filter(|_| method != "Pause")) };
    let Some((name, _)) = pick else { return Ok(false) };
    Ok(bus.call_method(Some(name.as_str()), PATH, Some(PLAYER), method, &()).is_ok())
}
