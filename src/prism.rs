//! Minecraft through Prism Launcher: instances start by command, with no Play button to look for.

use crate::apps::clean;
use crate::reflex::norm;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    /// Its folder, which is what `--launch` takes.
    pub id: String,
    pub name: String,
    /// When it was last played, in milliseconds. 0: never.
    pub last: i64,
}

#[derive(Debug, PartialEq)]
pub enum Wish {
    /// Whichever was played last.
    Latest,
    /// This one, if there is one of that name. `sure`: it can only mean an instance.
    Named { name: String, sure: bool },
}

/// Whether this asks to play Minecraft, rather than only to open the launcher.
pub fn wanted(said: &str) -> Option<Wish> {
    static RE: OnceLock<[Regex; 4]> = OnceLock::new();
    let re = RE.get_or_init(|| {
        [
            r"^open (?:minecraft|prism(?: launcher)?)(?: and then| and| then) (?:launch|start|play|run|open)(?: (?P<n>.+))?$",
            r"^(?:play|launch|start|run|open) (?P<n>.+?) (?:instance|modpack|mod pack)(?: (?:in|on|from|with) (?:minecraft|prism(?: launcher)?))?$",
            r"^(?:play|launch|start|run|open) (?P<n>.+?) (?:in|on|from|with) (?:minecraft|prism(?: launcher)?)$",
            r"^(?:play|launch|start|run) (?:my |some |the )?minecraft(?: (?P<n>.+))?$",
        ]
        .map(|r| Regex::new(r).expect("valid"))
    });
    let s = norm(said);
    let (i, c) = re.iter().enumerate().find_map(|(i, r)| Some((i, r.captures(&s)?)))?;
    let n = c.name("n").map_or("", |n| n.as_str());
    let n = ["my ", "the ", "a "].iter().fold(n, |n, p| n.strip_prefix(p).unwrap_or(n));
    let n = [" instance", " modpack", " mod pack", " game"].iter().fold(n, |n, p| n.strip_suffix(p).unwrap_or(n));
    if ["", "game", "it", "minecraft", "last", "latest", "last played", "instance", "in prism", "in prism launcher", "with prism", "with prism launcher"].contains(&n) {
        return Some(Wish::Latest);
    }
    // More steps follow, such as joining a server, and those need the screen.
    if format!(" {n} ").contains(" and ") {
        return None;
    }
    Some(Wish::Named { name: n.into(), sure: i == 1 })
}

fn value(text: &str, key: &str) -> Option<String> {
    let v = text.lines().find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key))?.1.trim();
    let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v);
    Some(v.replace("\\\"", "\"").replace("\\\\", "\\"))
}

fn read(data: &Path) -> Vec<Instance> {
    let set = std::fs::read_to_string(data.join("prismlauncher.cfg")).ok().and_then(|t| value(&t, "InstanceDir")).filter(|d| !d.is_empty());
    // join() keeps an absolute path as it is.
    let dir = data.join(set.unwrap_or_else(|| "instances".into()));
    let found = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|d| {
        let cfg = std::fs::read_to_string(d.path().join("instance.cfg")).ok()?;
        let id = d.file_name().to_string_lossy().into_owned();
        let last = value(&cfg, "lastLaunchTime").and_then(|v| v.parse().ok()).unwrap_or(0);
        Some(Instance { name: value(&cfg, "name").filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone()), id, last })
    });
    let mut v: Vec<Instance> = found.collect();
    v.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.name.cmp(&b.name)));
    v
}

/// All instances, the one played last first.
pub fn instances() -> Vec<Instance> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let data = std::env::var_os("XDG_DATA_HOME").map_or(home.join(".local/share"), PathBuf::from).join("PrismLauncher");
    let own = read(&data);
    if own.is_empty() { read(&home.join(".var/app/org.prismlauncher.PrismLauncher/data/PrismLauncher")) } else { own }
}

/// The instance of that name: exactly, or the only sensible one that has all its words.
pub fn pick<'a>(all: &'a [Instance], name: &str) -> Option<&'a Instance> {
    let n = clean(name);
    let has = |i: &&Instance| {
        let own = format!(" {} ", clean(&i.name));
        !n.is_empty() && n.split(' ').all(|w| own.contains(&format!(" {w} ")))
    };
    all.iter().find(|i| clean(&i.name) == n).or_else(|| all.iter().find(has)).or_else(|| all.iter().find(|i| clean(&i.name).replace(' ', "") == n.replace(' ', "")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_playing_from_opening() {
        for s in ["play minecraft", "Launch Minecraft.", "open minecraft and launch the game", "open prism launcher and play", "start my minecraft", "open prism and launch my last instance"] {
            assert_eq!(wanted(s), Some(Wish::Latest), "{s}");
        }
        let named = |n: &str, sure| Some(Wish::Named { name: n.into(), sure });
        assert_eq!(wanted("launch my skyblock instance"), named("skyblock", true));
        assert_eq!(wanted("play all the mods 10 in prism"), named("all the mods 10", false));
        assert_eq!(wanted("play minecraft 1.21"), named("1.21", false));
        for s in ["open minecraft", "launch prism launcher", "open prism", "play tetris", "open minecraft and join my server", "play minecraft and join my server", "install minecraft"] {
            assert!(!matches!(wanted(s), Some(Wish::Latest)) && !matches!(wanted(s), Some(Wish::Named { sure: true, .. })), "{s}: {:?}", wanted(s));
        }
    }

    #[test]
    fn reads_instances() {
        let d = std::env::temp_dir().join(format!("sky-crash-prism-{}", std::process::id()));
        for (id, cfg) in [("1.21.4", "[General]\nname=1.21.4\nlastLaunchTime=5\n"), ("ATM10", "[General]\nname=\"All the Mods 10\"\nlastLaunchTime=9\n"), ("new", "name=Fresh\n")] {
            std::fs::create_dir_all(d.join("games").join(id)).unwrap();
            std::fs::write(d.join("games").join(id).join("instance.cfg"), cfg).unwrap();
        }
        std::fs::write(d.join("prismlauncher.cfg"), "[General]\nInstanceDir=games\n").unwrap();
        let v = read(&d);
        std::fs::remove_dir_all(&d).ok();
        assert_eq!(v.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["ATM10", "1.21.4", "new"]);
        assert_eq!(pick(&v, "all the mods").unwrap().id, "ATM10");
        assert_eq!(pick(&v, "1.21.4").unwrap().id, "1.21.4");
        assert_eq!(pick(&v, "music on youtube"), None);
    }
}
