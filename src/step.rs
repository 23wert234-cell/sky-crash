//! The small set of things Sky Crash can do, and the text form the planner writes them in.

use crate::dexter::Gesture;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Open(String),
    Goto(String),
    /// A mouse gesture for Dexter-1, as an instruction in the form it was trained on.
    Mouse(Gesture, String),
    TypeInto { text: String, field: String, enter: bool },
    Write(String),
    Press(String),
    Scroll(i32),
    Focus(String),
    CloseWindow,
    /// Closes every window of an app.
    CloseApp(String),
    /// Play, Pause, Next or Previous, sent to whatever is playing.
    Media(&'static str),
    Desktop(Desktop),
    Run(String),
    /// Ends the plan with something to say.
    Answer(String),
    /// The plan continues once the screen has been looked at again.
    Look,
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Desktop {
    Workspace(String),
    MoveToWorkspace(String),
    Fullscreen,
    Float,
}

impl Step {
    /// Parses one planner line. The grammar makes other text impossible, so None means a truncated line.
    pub fn parse(line: &str) -> Option<Step> {
        let line = line.trim();
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        Some(match verb {
            "look" => Step::Look,
            "done" => Step::Done,
            "answer" => Step::Answer(some(rest)?),
            "open" => Step::Open(some(rest)?),
            "goto" => Step::Goto(some(rest)?),
            "press" => Step::Press(some(rest)?),
            "scroll" => Step::Scroll(if rest == "up" { -5 } else { 5 }),
            "write" => Step::Write(quoted(rest)?.0),
            "click" | "double-click" | "right-click" => {
                some(rest)?;
                let mut s = line.to_string();
                s[..1].make_ascii_uppercase();
                Step::Mouse(Gesture::of(line), s)
            }
            "type" => {
                let (text, after) = quoted(rest)?;
                let after = after.trim().strip_prefix("into ")?;
                let (field, enter) = match after.strip_suffix(" then enter") {
                    Some(f) => (f, true),
                    None => (after, false),
                };
                Step::TypeInto { text, field: some(field)?, enter }
            }
            _ => return None,
        })
    }

    /// What to say once this was the last step. None for things that are plain to see or hear.
    pub fn spoken(&self) -> Option<String> {
        Some(match self {
            Step::Scroll(_) | Step::Press(_) | Step::Focus(_) | Step::Desktop(Desktop::Workspace(_)) => return None,
            Step::Open(a) => format!("Opening {a}"),
            Step::Goto(u) if u.contains('?') => "Here you go".into(),
            Step::Goto(u) => format!("Opening {}", u.trim_start_matches("https://").trim_start_matches("www.").split('/').next().unwrap_or(u)),
            Step::CloseApp(a) => format!("Closed {a}"),
            Step::CloseWindow => "Closed".into(),
            Step::Media("Pause") => "Paused".into(),
            Step::Media(_) => return None,
            _ => "Done".into(),
        })
    }

    /// Short text for the HUD and for the planner's history.
    pub fn show(&self) -> String {
        match self {
            Step::Open(a) => format!("open {a}"),
            Step::Goto(u) => format!("goto {u}"),
            Step::Mouse(_, s) => {
                let mut s = s.clone();
                if let Some(c) = s.get_mut(..1) {
                    c.make_ascii_lowercase();
                }
                s
            }
            Step::TypeInto { text, field, enter } => {
                format!("type \"{text}\" into {field}{}", if *enter { " then enter" } else { "" })
            }
            Step::Write(t) => format!("write \"{t}\""),
            Step::Press(k) => format!("press {k}"),
            Step::Scroll(n) => format!("scroll {}", if *n < 0 { "up" } else { "down" }),
            Step::Focus(w) => format!("switch to {w}"),
            Step::CloseWindow => "close window".into(),
            Step::CloseApp(a) => format!("close {a}"),
            Step::Media(m) => format!("{} the media", m.to_lowercase()),
            Step::Desktop(Desktop::Workspace(n)) => format!("workspace {n}"),
            Step::Desktop(Desktop::MoveToWorkspace(n)) => format!("move window to workspace {n}"),
            Step::Desktop(Desktop::Fullscreen) => "fullscreen".into(),
            Step::Desktop(Desktop::Float) => "float".into(),
            Step::Run(c) => format!("run {c}"),
            Step::Answer(t) => t.clone(),
            Step::Look => "look".into(),
            Step::Done => "done".into(),
        }
    }
}

/// Splits `"some text" rest`.
fn quoted(s: &str) -> Option<(String, &str)> {
    let s = s.trim().strip_prefix('"')?;
    let (a, b) = s.split_once('"')?;
    Some((a.to_string(), b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_lines() {
        assert_eq!(
            Step::parse("type \"rye bread\" into the \"Search\" field then enter"),
            Some(Step::TypeInto { text: "rye bread".into(), field: "the \"Search\" field".into(), enter: true })
        );
        let s = Step::parse("double-click the \"Music\" folder").unwrap();
        assert_eq!(s, Step::Mouse(Gesture::Double, "Double-click the \"Music\" folder".into()));
        assert_eq!(s.show(), "double-click the \"Music\" folder");
        assert_eq!(Step::parse("answer It costs $3."), Some(Step::Answer("It costs $3.".into())));
        assert_eq!(Step::parse("type \"unfinished"), None);
        assert_eq!(Step::parse("press"), None);
    }
}
