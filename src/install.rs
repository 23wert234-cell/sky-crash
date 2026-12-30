//! "Install minecraft": through the package manager, in a terminal the user can see. Never by
//! clicking through websites.

use crate::engine::Stop;
use crate::maker::has;
use crate::reflex::norm;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Package {
    /// What the user is asked about.
    pub name: String,
    pub from: &'static str,
    /// Something users should know before they agree.
    pub note: &'static str,
    command: Vec<String>,
}

/// Names as spoken; then packages in Arch's own repositories, on Flathub, and in the AUR.
#[rustfmt::skip]
const KNOWN: &[(&[&str], &str, &str, &str)] = &[
    // Prism is in the official repositories, and starts instances by command.
    (&["prism launcher", "prism", "minecraft", "minecraft launcher", "minecraft java"], "prismlauncher", "org.prismlauncher.PrismLauncher", ""),
    (&["official minecraft launcher", "official minecraft", "mojang launcher"], "", "com.mojang.Minecraft", "minecraft-launcher"),
    (&["chrome", "google chrome"], "", "com.google.Chrome", "google-chrome"),
    (&["chromium"], "chromium", "org.chromium.Chromium", ""),
    (&["brave", "brave browser"], "", "com.brave.Browser", "brave-bin"),
    (&["zen", "zen browser"], "", "app.zen_browser.zen", "zen-browser-bin"),
    (&["spotify"], "spotify-launcher", "com.spotify.Client", "spotify"),
    (&["discord"], "discord", "com.discordapp.Discord", ""),
    (&["steam"], "steam", "com.valvesoftware.Steam", ""),
    (&["vs code", "vscode", "visual studio code"], "", "com.visualstudio.code", "visual-studio-code-bin"),
    (&["obs", "obs studio"], "obs-studio", "com.obsproject.Studio", ""),
    (&["vlc", "vlc player"], "vlc", "org.videolan.VLC", ""),
    (&["gimp"], "gimp", "org.gimp.GIMP", ""),
    (&["krita"], "krita", "org.kde.krita", ""),
    (&["inkscape"], "inkscape", "org.inkscape.Inkscape", ""),
    (&["blender"], "blender", "org.blender.Blender", ""),
    (&["libreoffice", "libre office", "office"], "libreoffice-fresh", "org.libreoffice.LibreOffice", ""),
    (&["telegram"], "telegram-desktop", "org.telegram.desktop", ""),
    (&["signal"], "signal-desktop", "org.signal.Signal", ""),
    (&["slack"], "", "com.slack.Slack", "slack-desktop"),
    (&["zoom"], "", "us.zoom.Zoom", "zoom"),
    (&["obsidian"], "obsidian", "md.obsidian.Obsidian", ""),
    (&["thunderbird"], "thunderbird", "org.mozilla.Thunderbird", ""),
    (&["heroic", "heroic games launcher", "epic games", "epic games launcher"], "", "com.heroicgameslauncher.hgl", "heroic-games-launcher-bin"),
    (&["lutris"], "lutris", "net.lutris.Lutris", ""),
    (&["roblox", "sober"], "", "org.vinegarhq.Sober", ""),
    (&["kolourpaint", "kolour paint"], "kolourpaint", "org.kde.kolourpaint", ""),
];

/// The app in "install X", when that is all it is about. The second part: open it afterwards.
pub fn wanted(said: &str) -> Option<(String, bool)> {
    let s = norm(said);
    let s = s.strip_prefix("i want to ").or(s.strip_prefix("i want you to ")).unwrap_or(&s);
    let p = ["download and install ", "install ", "get me ", "download "].iter().find(|p| s.starts_with(**p))?;
    let mut x = &s[p.len()..];
    let mut open = false;
    for e in [" and then open it", " and open it", " then open it", " and launch it", " and start it", " and run it", " and play it"] {
        if let Some(r) = x.strip_suffix(e) {
            (x, open) = (r, true);
        }
    }
    for e in [" on my computer", " on this computer", " on my pc", " for linux", " app", " application", " game", " program"] {
        x = x.strip_suffix(e).unwrap_or(x);
    }
    for a in ["the ", "a ", "an ", "my "] {
        x = x.strip_prefix(a).unwrap_or(x);
    }
    let w: Vec<&str> = x.split(' ').collect();
    // Things on a page, and parts of an app, are not packages.
    const NOT: &[&str] = &["it", "this", "that", "them", "extension", "addon", "plugin", "mod", "mods", "theme", "update", "updates", "file", "page", "website", "video", "picture", "image", "here", "and", "then", "from", "in", "all"];
    if w.len() > 5 || x.is_empty() || w.iter().any(|w| NOT.contains(w)) {
        return None;
    }
    // "Download" and "get me" could mean anything, unless it is an app everyone knows.
    if !p.contains("install") && !KNOWN.iter().any(|k| k.0.contains(&x)) {
        return None;
    }
    Some((x.to_string(), open))
}

fn ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).args(args).env("LC_ALL", "C").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn package(name: &str, from: &'static str, note: &'static str, command: &[&str]) -> Package {
    Package { name: name.into(), from, note, command: command.iter().map(|s| s.to_string()).collect() }
}

fn flatpak(name: &str, id: &str) -> Package {
    let run = "flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo && exec flatpak install --user -y flathub \"$1\"";
    package(name, "Flathub", "", &["sh", "-c", run, "sh", id])
}

/// The package to install for a name, or None when no source here has it.
pub fn find(name: &str) -> Option<Package> {
    let title: String = name.split(' ').map(|w| w[..1].to_uppercase() + &w[1..]).collect::<Vec<_>>().join(" ");
    let helper = ["paru", "yay"].into_iter().find(|h| has(h));
    let pacman = |p: &str| has("pacman") && ok("pacman", &["-Si", "--", p]);
    let known = KNOWN.iter().find(|k| k.0.contains(&name));
    let title = if known.is_some_and(|k| k.1 == "prismlauncher") { "Prism Launcher".to_string() } else { title };
    const USERS: &str = "It is made by a user and not checked by Arch";
    if let Some((_, repo, flat, aur)) = known {
        if !repo.is_empty() && pacman(repo) {
            return Some(package(&title, "the Arch repositories", "", &["sudo", "pacman", "-S", "--needed", "--noconfirm", "--", repo]));
        }
        if !flat.is_empty() && has("flatpak") {
            return Some(flatpak(&title, flat));
        }
        if let Some(h) = helper.filter(|_| !aur.is_empty()) {
            return Some(package(&title, "the AUR", USERS, &[h, "-S", "--needed", "--noconfirm", "--", aur]));
        }
    }
    // Only a package of exactly this name. A guess could install something else.
    let mut names = vec![name.replace(' ', "-"), name.replace(' ', "")];
    names.dedup();
    let plain = |n: &String| n.starts_with(|c: char| c.is_ascii_alphanumeric()) && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c));
    names.retain(plain);
    for n in &names {
        if pacman(n) {
            return Some(package(n, "the Arch repositories", "", &["sudo", "pacman", "-S", "--needed", "--noconfirm", "--", n]));
        }
        if has("apt-get") && ok("apt-cache", &["show", "--", n]) {
            return Some(package(n, "your distribution", "", &["sudo", "apt-get", "install", "-y", "--", n]));
        }
        if has("dnf") && ok("dnf", &["-q", "info", n]) {
            return Some(package(n, "your distribution", "", &["sudo", "dnf", "install", "-y", n]));
        }
    }
    if has("flatpak") {
        let out = Command::new("flatpak").args(["search", "--columns=name,application", name]).output().ok()?;
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        let hit = out.lines().filter_map(|l| l.split_once('\t')).find(|(n, id)| n.trim().eq_ignore_ascii_case(name) && id.contains('.') && !id.starts_with('-'));
        if let Some((n, id)) = hit {
            return Some(flatpak(n.trim(), id.trim()));
        }
    }
    let h = helper?;
    names.iter().find(|n| ok(h, &["-Si", "--", n])).map(|n| package(n, "the AUR", USERS, &[h, "-S", "--needed", "--noconfirm", "--", n]))
}

/// A terminal, and what goes before the command to run in it.
fn terminal() -> Option<Vec<String>> {
    const T: &[(&str, &[&str])] = &[
        ("kitty", &[]), ("foot", &[]), ("ghostty", &["-e"]), ("alacritty", &["-e"]), ("wezterm", &["start", "--"]),
        ("konsole", &["-e"]), ("gnome-terminal", &["--wait", "--"]), ("ptyxis", &["--"]), ("xterm", &["-e"]), ("xdg-terminal-exec", &[]),
    ];
    let own = std::env::var("TERMINAL").unwrap_or_default();
    let t = T.iter().find(|t| t.0 == own && has(t.0)).or_else(|| T.iter().find(|t| has(t.0)))?;
    Some(std::iter::once(t.0).chain(t.1.iter().copied()).map(String::from).collect())
}

/// Installs it in a terminal window, where the user types their own password, and waits.
pub fn run(p: &Package, stop: &Stop) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let t = terminal().context("I found no terminal to install it in")?;
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).context("XDG_RUNTIME_DIR is not set")?;
    let result = base.join(format!("sky-crash-install-{}", std::process::id()));
    std::fs::remove_file(&result).ok();
    let script = r#"r=$1; shift; echo "Sky Crash is installing: $*"; echo; "$@"; c=$?
if [ $c != 0 ]; then echo; echo "That did not work. Press Enter to close."; echo $c > "$r"; read -r _; else echo $c > "$r"; fi"#;
    let mut child = Command::new(&t[0])
        .args(&t[1..])
        .args(["sh", "-c", script, "sky-crash"])
        .arg(&result)
        .args(&p.command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("could not start {}", t[0]))?;
    let start = Instant::now();
    let mut gone: Option<Instant> = None;
    let code = loop {
        if let Some(c) = std::fs::read_to_string(&result).ok().and_then(|s| s.trim().parse::<i32>().ok()) {
            break Some(c);
        }
        if stop.load(Ordering::SeqCst) {
            // Half an installation is worse than a finished one; the user can stop it in the window.
            bail!("I stopped watching. The installation goes on in its window");
        }
        // Some terminals hand over to a running one and end at once.
        if gone.is_none() && child.try_wait()?.is_some() {
            gone = Some(Instant::now());
        }
        let single = !["gnome-terminal", "ptyxis", "xdg-terminal-exec", "ghostty", "wezterm"].contains(&t[0].as_str());
        if gone.is_some_and(|g| g.elapsed() > Duration::from_secs(1)) && single {
            break None;
        }
        if start.elapsed() > Duration::from_secs(3600) {
            bail!("The installation is still not finished; I stopped watching it");
        }
        std::thread::sleep(Duration::from_millis(150));
    };
    std::fs::remove_file(&result).ok();
    std::thread::spawn(move || child.wait());
    match code {
        Some(0) => Ok(()),
        Some(_) => bail!("{} was not installed; the terminal window says why", p.name),
        None => bail!("{} was not installed; its window was closed", p.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_apps_from_other_things() {
        let w = |s: &str| wanted(s);
        assert_eq!(w("Install Minecraft."), Some(("minecraft".into(), false)));
        assert_eq!(w("can you install the minecraft launcher and open it"), Some(("minecraft launcher".into(), true)));
        assert_eq!(w("download and install visual studio code"), Some(("visual studio code".into(), false)));
        assert_eq!(w("download spotify for me"), Some(("spotify".into(), false)));
        for s in ["install this extension", "download the file", "install the update", "download a picture of a cat", "install", "open minecraft", "how do i install minecraft"] {
            assert_eq!(w(s), None, "{s}");
        }
    }
}
