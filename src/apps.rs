//! Installed apps, from their desktop files.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default)]
pub struct App {
    pub name: String,
    generic: String,
    keywords: String,
    categories: String,
    id: String,
    exec: String,
    terminal: bool,
    wm_class: String,
}

#[derive(Default)]
pub struct Apps(Vec<App>);

/// What people call a kind of app, and the desktop category behind it.
#[rustfmt::skip]
const KINDS: &[(&[&str], &str)] = &[
    (&["browser", "web browser", "internet"], "WebBrowser"),
    (&["terminal", "console", "shell"], "TerminalEmulator"),
    (&["files", "file manager", "file browser", "explorer"], "FileManager"),
    (&["text editor", "editor", "notepad", "notes"], "TextEditor"),
    (&["calculator"], "Calculator"),
    (&["mail", "email"], "Email"),
    (&["settings", "system settings"], "Settings"),
];

/// Words that point at whatever is there, and name no app.
pub const VAGUE: &[&str] = &["app", "application", "program", "game", "window", "it", "this", "that", "this app", "this game", "video", "music", "page"];

pub fn clean(s: &str) -> String {
    let s: String = s.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Apps {
    pub fn load() -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let mut dirs = vec![std::env::var_os("XDG_DATA_HOME").map_or(home.join(".local/share"), PathBuf::from)];
        let sys = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
        dirs.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
        dirs.extend(["/usr/local/share", "/usr/share", "/var/lib/flatpak/exports/share"].map(PathBuf::from));
        dirs.push(home.join(".local/share/flatpak/exports/share"));
        let (mut seen, mut out) = (HashSet::new(), vec![]);
        for d in dirs {
            for f in std::fs::read_dir(d.join("applications")).into_iter().flatten().flatten() {
                let id = f.file_name().to_string_lossy().into_owned();
                // The first directory wins, so a user's own file hides the system one.
                if !id.ends_with(".desktop") || !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(a) = std::fs::read_to_string(f.path()).ok().and_then(|t| parse(&id, &t)) {
                    out.push(a);
                }
            }
        }
        Self(out)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The app a user means by `name`, if one clearly fits.
    pub fn find(&self, name: &str) -> Option<&App> {
        let n = clean(name);
        let n = n.strip_prefix("the ").or(n.strip_prefix("a ")).or(n.strip_prefix("my ")).unwrap_or(&n);
        let n = n.strip_suffix(" app").unwrap_or(n);
        // "Launch the game" is about something on the screen, not an app with that keyword.
        if n.is_empty() || VAGUE.contains(&n) {
            return None;
        }
        if let Some(k) = KINDS.iter().find(|k| k.0.contains(&n)) {
            if let Some(a) = self.default_for(k.1) {
                return Some(a);
            }
        }
        // Whoever has Prism Launcher plays Minecraft with it.
        if ["minecraft", "minecraft launcher", "prism"].contains(&n) {
            if let Some(a) = self.prism() {
                return Some(a);
            }
        }
        let score = |a: &App| {
            let (name, id) = (clean(&a.name), clean(a.id.trim_end_matches(".desktop")));
            let words = |s: &str| format!(" {s} ").contains(&format!(" {n} "));
            if name == n || id == n { 0 }
            else if words(&name) { 1 }
            else if words(&id) || clean(&a.generic) == n || name.replace(' ', "") == n.replace(' ', "") { 2 }
            else if a.keywords.split(';').any(|k| clean(k) == n) { 3 }
            else { 9 }
        };
        self.0.iter().map(|a| (score(a), a.name.len(), a)).filter(|s| s.0 < 9).min_by_key(|s| (s.0, s.1)).map(|s| s.2)
    }

    pub fn prism(&self) -> Option<&App> {
        self.0.iter().find(|a| a.id.to_lowercase().contains("prismlauncher"))
    }

    fn default_for(&self, category: &str) -> Option<&App> {
        let fits = |a: &&App| a.categories.split(';').any(|c| c == category);
        if category == "WebBrowser" {
            let out = Command::new("xdg-settings").args(["get", "default-web-browser"]).output().ok();
            let id = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            if let Some(a) = self.0.iter().find(|a| a.id == id) {
                return Some(a);
            }
        }
        if category == "TerminalEmulator" {
            let t = std::env::var("TERMINAL").unwrap_or_default();
            if let Some(a) = self.0.iter().filter(fits).find(|a| !t.is_empty() && a.exec.contains(&t)) {
                return Some(a);
            }
        }
        self.0.iter().filter(fits).min_by_key(|a| a.name.len())
    }

    /// All app names, for a model to choose from.
    pub fn names(&self) -> String {
        let mut v: Vec<&str> = self.0.iter().map(|a| a.name.as_str()).collect();
        v.sort_unstable();
        v.dedup();
        v.truncate(150);
        v.join(", ")
    }

    /// Names of apps mentioned in a longer goal, for the planner to choose from.
    pub fn mentioned(&self, goal: &str) -> Vec<String> {
        let words: Vec<String> = clean(goal).split(' ').map(String::from).collect();
        if !words.iter().any(|w| ["open", "start", "launch", "run", "use", "in", "with"].contains(&w.as_str())) {
            return vec![];
        }
        let mut out: Vec<String> = vec![];
        for n in (1..=3).rev() {
            for w in words.windows(n) {
                let phrase = w.join(" ");
                if n == 1 && (phrase.len() < 3 || ["open", "the", "and", "use", "run", "new", "start"].contains(&phrase.as_str())) {
                    continue;
                }
                if let Some(a) = self.find(&phrase) {
                    if !out.contains(&a.name) && out.len() < 6 {
                        out.push(a.name.clone());
                    }
                }
            }
        }
        out
    }
}

fn parse(id: &str, text: &str) -> Option<App> {
    let mut a = App { id: id.into(), ..App::default() };
    let mut on = false;
    for line in text.lines() {
        if line.starts_with('[') {
            on = line.trim() == "[Desktop Entry]";
            continue;
        }
        let Some((k, v)) = line.split_once('=').filter(|_| on) else { continue };
        let v = v.trim();
        match k.trim() {
            "Name" => a.name = v.into(),
            "GenericName" => a.generic = v.into(),
            "Keywords" => a.keywords = v.into(),
            "Categories" => a.categories = v.into(),
            "Exec" => a.exec = v.into(),
            "StartupWMClass" => a.wm_class = v.into(),
            "Terminal" => a.terminal = v == "true",
            "NoDisplay" | "Hidden" if v == "true" => return None,
            "Type" if v != "Application" => return None,
            _ => {}
        }
    }
    (!a.name.is_empty() && !a.exec.is_empty() && !a.id.starts_with("sky-crash")).then_some(a)
}

impl App {
    pub fn is_game(&self) -> bool {
        self.categories.split(';').any(|c| c == "Game")
    }

    /// What its windows may call themselves.
    pub fn window_names(&self) -> Vec<String> {
        let id = self.id.trim_end_matches(".desktop");
        let program = self.exec.split(' ').next().unwrap_or("").rsplit('/').next().unwrap_or("");
        let mut v = vec![self.wm_class.clone(), id.into(), id.rsplit('.').next().unwrap_or(id).into(), self.name.clone()];
        // A launcher script says nothing about the app behind it.
        if !["sh", "bash", "env", "flatpak", "steam", "python3", "gtk-launch"].contains(&program) {
            v.push(program.into());
        }
        v.retain(|s| !s.is_empty());
        v
    }

    pub fn launch(&self) -> std::io::Result<()> {
        self.launch_with(&[])
    }

    pub fn launch_with(&self, args: &[&str]) -> std::io::Result<()> {
        // Field codes (%u, %F, ...) stand for files, and there are none.
        let mut cmd = String::new();
        let mut it = self.exec.chars();
        while let Some(c) = it.next() {
            match c {
                '%' => {
                    if it.next() == Some('%') {
                        cmd.push('%');
                    }
                }
                c => cmd.push(c),
            }
        }
        if self.terminal {
            let t = std::env::var("TERMINAL").unwrap_or_else(|_| "xdg-terminal-exec".into());
            cmd = if t == "xdg-terminal-exec" { format!("{t} {cmd}") } else { format!("{t} -e {cmd}") };
        }
        run(&format!("exec {cmd} \"$@\""), args)
    }
}

/// Starts a command on its own, so it outlives this program.
pub fn spawn(cmd: &str) -> std::io::Result<()> {
    run(cmd, &[])
}

fn run(cmd: &str, args: &[&str]) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new("sh")
        .args(["-c", cmd, "sh"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn sample() -> Apps {
        let f = |id: &str, name: &str, generic: &str, cat: &str| {
            parse(id, &format!("[Desktop Entry]\nType=Application\nName={name}\nGenericName={generic}\nCategories={cat}\nExec={id} %U\n[Desktop Action x]\nName=Other\n")).unwrap()
        };
        Apps(vec![
            f("firefox.desktop", "Firefox", "Web Browser", "Network;WebBrowser;"),
            f("org.gnome.Nautilus.desktop", "Files", "", "FileManager;"),
            f("org.gnome.TextEditor.desktop", "Text Editor", "", "TextEditor;"),
            f("code.desktop", "Visual Studio Code", "Text Editor", "Development;"),
            f("kitty.desktop", "kitty", "Terminal emulator", "TerminalEmulator;"),
        ])
    }

    #[test]
    fn finds_what_people_say() {
        let a = sample();
        let name = |s: &str| a.find(s).map(|a| a.name.as_str());
        assert_eq!(name("firefox"), Some("Firefox"));
        assert_eq!(name("the text editor"), Some("Text Editor"));
        assert_eq!(name("a terminal"), Some("kitty"));
        assert_eq!(name("file manager"), Some("Files"));
        assert_eq!(name("Visual Studio"), Some("Visual Studio Code"));
        assert_eq!(name("nautilus"), Some("Files"));
        assert_eq!(name("my downloads"), None);
        assert_eq!(name("fire"), None);
    }

    #[test]
    fn goals_mention_apps() {
        let a = sample();
        assert_eq!(a.mentioned("open firefox and search for cats"), ["Firefox"]);
        assert!(a.mentioned("click the files button").is_empty());
    }
}
