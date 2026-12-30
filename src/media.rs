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

/// Sends Play, Pause, Next or Previous to the player it fits best. False when there is none.
pub fn control(method: &str) -> Result<bool> {
    // A player that hangs must not hang us.
    let bus = Builder::session()?.method_timeout(Duration::from_millis(700)).build()?;
    let r = bus.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &())?;
    let names: Vec<String> = r.body().deserialize()?;
    let players = names.iter().filter(|n| n.starts_with("org.mpris.MediaPlayer2.") && !n.ends_with(".playerctld"));
    let found: Vec<(&String, String)> = players.filter_map(|n| status(&bus, n).map(|s| (n, s))).collect();
    let is = |s: &str| found.iter().find(|p| p.1 == s);
    let pick = if method == "Play" { is("Paused").or(is("Stopped")).or(is("Playing")) } else { is("Playing").or(is("Paused").filter(|_| method != "Pause")) };
    let Some((name, _)) = pick else { return Ok(false) };
    Ok(bus.call_method(Some(name.as_str()), PATH, Some(PLAYER), method, &()).is_ok())
}
