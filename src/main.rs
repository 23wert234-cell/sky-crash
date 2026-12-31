//! Sky Crash: say what you want done on your desktop.

mod agent;
mod apps;
mod audio;
mod config;
mod craft;
mod daemon;
mod desk;
mod dexter;
mod engine;
mod frame;
mod hud;
mod hypr;
mod install;
mod kde;
mod keys;
mod maker;
mod media;
mod net;
mod pen;
mod planner;
mod play;
mod prism;
mod reflex;
mod sites;
mod step;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "sky-crash", version, about = "Say what you want done on your desktop")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run in the background: hotkeys, HUD and warm model connections
    Daemon,
    /// Start listening, or finish the sentence if already listening
    Listen,
    /// Do something, given as text
    Do {
        /// Return at once instead of waiting for the result
        #[arg(long)]
        no_wait: bool,
        #[arg(required = true, trailing_var_arg = true)]
        goal: Vec<String>,
    },
    /// Stop whatever is running, listening or speaking
    Stop,
    /// Allow what it is asking about
    Yes,
    /// Refuse what it is asking about
    No,
    /// Show or hide the HUD
    Hud,
    /// How much it says aloud
    Speech { mode: config::SpeechMode },
    /// What it is doing now
    Status,
    /// Restart the daemon, for example after editing the config
    Restart,
    /// Shut the daemon down
    Quit,
    /// Check the desktop, the models, the microphone tools and the hotkeys
    Doctor,
    /// Measure how fast each part is on this machine
    Bench,
}

fn main() {
    let r = match Cli::parse().cmd {
        None => daemon::send("start", true).map(|_| println!("Sky Crash is running. Try: sky-crash do scroll down")),
        Some(Cmd::Daemon) => daemon::run(),
        Some(Cmd::Listen) => daemon::send("listen", true).map(|_| ()),
        Some(Cmd::Do { no_wait, goal }) => daemon::request(&goal.join(" "), !no_wait),
        Some(Cmd::Stop) => daemon::send("stop", false).map(|_| ()),
        Some(Cmd::Yes) => daemon::send("yes", false).map(|_| ()),
        Some(Cmd::No) => daemon::send("no", false).map(|_| ()),
        Some(Cmd::Hud) => daemon::send("hud", true).map(|s| println!("{s}")),
        Some(Cmd::Speech { mode }) => {
            let m = format!("{mode:?}").to_lowercase();
            daemon::send(&format!("speech {m}"), true).map(|_| ())
        }
        Some(Cmd::Status) => daemon::send("status", false).map(|s| println!("{s}")),
        Some(Cmd::Restart) => daemon::restart(),
        Some(Cmd::Quit) => daemon::send("quit", false).map(|_| ()),
        Some(Cmd::Doctor) => daemon::doctor(),
        Some(Cmd::Bench) => daemon::bench(),
    };
    if let Err(e) = r {
        eprintln!("sky-crash: {e:#}");
        std::process::exit(1);
    }
}
