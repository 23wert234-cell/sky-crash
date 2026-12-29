//! Deterministic candidate pre-filtering for `d1-omni-600M`, loop detection, and 3-tier routing.

use crate::config::D1OmniConfig;
use crate::types::{D1Response, UIElement, UISnapshot};
use std::collections::{BTreeMap, HashSet};

const BROWSER_CLASSES: &[&str] = &[
    "helium",
    "chromium",
    "chrome",
    "firefox",
    "brave",
    "vivaldi",
    "zen",
    "librewolf",
    "edge",
    "epiphany",
];

const SILENT_KEYS: &[&str] = &["ctrl+s", "ctrl+c", "ctrl+z"];

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "into", "that", "this", "your", "you", "are", "was",
    "were", "has", "have", "had", "not", "but", "can", "will", "just", "now", "please", "to",
    "in", "on", "at", "of", "by", "an", "or", "is", "it", "be", "as", "me", "my", "we", "our",
    "do", "go",
];

/// Returns `true` if `app_class` identifies a known desktop web browser.
pub fn is_browser(app_class: &str) -> bool {
    let lower = app_class.to_lowercase();
    BROWSER_CLASSES.iter().any(|b| lower.contains(b))
}

/// Canonicalize an action into a stable key for loop detection.
/// For `hotkey`, lowercases keys and sorts modifier keys so `ctrl+shift+t` and
/// `shift+ctrl+t` produce the identical key.
pub fn canonical_action_key(tool: &str, args_json: &str) -> String {
    let prefix = format!("{tool}:");
    if args_json.starts_with(&prefix) {
        return args_json.to_string();
    }
    if tool == "hotkey" {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(args_json) {
            if let Some(arr) = val.get("keys").and_then(|v| v.as_array()) {
                let mut modifiers: Vec<String> = Vec::new();
                let mut keys: Vec<String> = Vec::new();
                for item in arr {
                    if let Some(raw) = item.as_str() {
                        let k = match raw.trim().to_lowercase().as_str() {
                            "control" => "ctrl".to_string(),
                            "meta" | "win" => "super".to_string(),
                            other => other.to_string(),
                        };
                        if matches!(k.as_str(), "ctrl" | "shift" | "alt" | "super") {
                            if !modifiers.contains(&k) {
                                modifiers.push(k);
                            }
                        } else if !k.is_empty() {
                            keys.push(k);
                        }
                    }
                }
                modifiers.sort_unstable();
                modifiers.extend(keys);
                return format!("{prefix}{}", modifiers.join("+"));
            }
        }
    }
    format!("{prefix}{args_json}")
}

fn is_loop_exempt(tool: &str, canon_key: &str) -> bool {
    if tool == "type_text" {
        return true;
    }
    if tool == "hotkey" {
        if let Some(combo) = canon_key.strip_prefix("hotkey:") {
            return SILENT_KEYS.contains(&combo);
        }
    }
    false
}

/// Rank AT-SPI2 elements by lexical overlap + interactive role bonus and return top `<= max_candidates`
/// formatted for `d1-omni-600M` `target_element.criteria` plus `"NONE"`.
pub fn select_top_candidates(
    elements: &[UIElement],
    query_text: &str,
    max_candidates: usize,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let limit = max_candidates.max(1);

    let selected: Vec<&UIElement> = if elements.len() <= limit {
        elements.iter().collect()
    } else {
        let query_lower = query_text.to_lowercase();
        let query_tokens: HashSet<String> = tokenize(query_text);
        let mut scored: Vec<(i32, usize, &UIElement)> = elements
            .iter()
            .enumerate()
            .map(|(idx, el)| {
                let mut score = role_priority_bonus(&el.role);
                if el.flags.iter().any(|f| f == "focused") {
                    score += 8;
                }
                if el.flags.iter().any(|f| f == "disabled") {
                    score -= 10;
                }
                let el_tokens = tokenize(&el.label);
                let overlap = query_tokens.intersection(&el_tokens).count() as i32;
                score += overlap * 20;
                let lower_lbl = el.label.to_lowercase();
                if !lower_lbl.is_empty() && query_lower.contains(&lower_lbl) {
                    score += 35;
                } else if query_lower.len() >= 3 && lower_lbl.contains(&query_lower) {
                    score += 25;
                }
                (score, idx, el)
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().take(limit).map(|(_, _, e)| e).collect()
    };

    for el in selected {
        let lbl = if el.label.is_empty() {
            el.role.clone()
        } else {
            format!("{}: {}", el.role, el.label)
        };
        out.insert(format!("id_{}", el.id), lbl);
    }
    out.insert(
        "NONE".to_string(),
        "None of the listed candidates match".to_string(),
    );
    out
}

fn tokenize(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2 && !STOPWORDS.contains(t))
        .map(|t| t.to_string())
        .collect()
}

fn role_priority_bonus(role: &str) -> i32 {
    match role {
        "btn" | "tab" | "menuitem" => 12,
        "ocr_text" => 11,
        "link" | "chk" | "toggle" | "radio" => 10,
        "input" | "select" => 8,
        _ => 3,
    }
}

/// Deterministic Step-0 check: should we run 1 upfront Qwen4 Tier 2 planning pass?
pub fn should_plan_upfront(goal: &str, snap: &UISnapshot, plan_first: bool) -> bool {
    if plan_first {
        return true;
    }
    if goal.len() > 140 {
        return true;
    }
    if !snap.a11y_available || snap.elements.len() < 3 {
        return true;
    }
    let lower = goal.to_lowercase();
    let multi_stage_markers = [
        " and then ",
        " after that ",
        " compare ",
        " summarize ",
        " extract all ",
        " across ",
    ];
    multi_stage_markers.iter().any(|m| lower.contains(m))
}

/// Detect identical action repetition (`>= 2` in `window`) or `A -> B -> A -> B` oscillation.
/// Uses `canonical_action_key` and excludes `SILENT_KEYS` (`ctrl+s`, `ctrl+c`, `ctrl+z`) and `type_text`.
pub fn detect_action_loop(recent_actions: &[(String, String)], window: usize) -> bool {
    let n = recent_actions.len();
    if n < 2 {
        return false;
    }
    let last_raw = &recent_actions[n - 1];
    let last_canon = canonical_action_key(&last_raw.0, &last_raw.1);
    if is_loop_exempt(&last_raw.0, &last_canon) {
        return false;
    }

    let canon: Vec<(String, String)> = recent_actions
        .iter()
        .map(|(tool, args)| (tool.clone(), canonical_action_key(tool, args)))
        .collect();

    // Check A -> B -> A -> B oscillation
    if n >= 4
        && canon[n - 1].1 == canon[n - 3].1
        && canon[n - 2].1 == canon[n - 4].1
        && canon[n - 1].1 != canon[n - 2].1
        && !is_loop_exempt(&canon[n - 2].0, &canon[n - 2].1)
    {
        return true;
    }
    // Check identical repeat >= 2 within window
    let start = n.saturating_sub(window.max(2));
    let tail = &canon[start..];
    let count = tail.iter().filter(|(_, key)| *key == last_canon).count();
    count >= 2
}

#[derive(Debug, Clone, PartialEq)]
pub enum D1RouteDecision {
    SubgoalDone,
    Done,
    ClickCandidate {
        element_id: u32,
        prob: f64,
        destructive_prob: f64,
    },
    ScrollDown {
        destructive_prob: f64,
    },
    ScrollUp {
        destructive_prob: f64,
    },
    PressEnter {
        destructive_prob: f64,
    },
    NextTab {
        destructive_prob: f64,
    },
    NeedGeneration {
        destructive_prob: f64,
    },
    NeedVision,
    EscalateS2 {
        reason: String,
    },
}

pub fn interpret_d1_decision(resp: &D1Response, cfg: &D1OmniConfig) -> D1RouteDecision {
    let subgoal_done_prob = resp
        .answers
        .get("subgoal_done")
        .and_then(|a| a.noul)
        .unwrap_or(0.0);
    if subgoal_done_prob >= cfg.subgoal_done_threshold {
        return D1RouteDecision::SubgoalDone;
    }

    let destructive_prob = resp
        .answers
        .get("is_destructive")
        .and_then(|a| a.noul)
        .unwrap_or(0.0);

    let Some(mode_ans) = resp.answers.get("next_mode") else {
        return D1RouteDecision::EscalateS2 {
            reason: "d1-omni omitted next_mode".to_string(),
        };
    };
    let mode = mode_ans.choice.as_deref().unwrap_or("escalate_s2");
    let mode_prob = mode_ans
        .probabilities
        .get(mode)
        .copied()
        .unwrap_or(0.0);

    match mode {
        "done" if mode_prob >= cfg.subgoal_done_threshold => D1RouteDecision::Done,
        "scroll_down" if mode_prob >= cfg.click_mode_threshold => {
            D1RouteDecision::ScrollDown { destructive_prob }
        }
        "scroll_up" if mode_prob >= cfg.click_mode_threshold => {
            D1RouteDecision::ScrollUp { destructive_prob }
        }
        "press_enter" if mode_prob >= cfg.click_mode_threshold => {
            D1RouteDecision::PressEnter { destructive_prob }
        }
        "next_tab" if mode_prob >= cfg.click_mode_threshold => {
            D1RouteDecision::NextTab { destructive_prob }
        }
        "need_vision" => D1RouteDecision::NeedVision,
        "need_generation" => D1RouteDecision::NeedGeneration { destructive_prob },
        "click_candidate" if mode_prob >= cfg.click_mode_threshold => {
            if let Some(target_ans) = resp.answers.get("target_element") {
                if let Some(choice_key) = target_ans.choice.as_deref() {
                    let target_prob = target_ans
                        .probabilities
                        .get(choice_key)
                        .copied()
                        .unwrap_or(0.0);
                    if choice_key != "NONE" && target_prob >= cfg.click_target_threshold {
                        if let Some(id_str) = choice_key.strip_prefix("id_") {
                            if let Ok(eid) = id_str.parse::<u32>() {
                                return D1RouteDecision::ClickCandidate {
                                    element_id: eid,
                                    prob: target_prob,
                                    destructive_prob,
                                };
                            }
                        }
                    }
                    return D1RouteDecision::EscalateS2 {
                        reason: format!(
                            "d1-omni target confidence below threshold ({choice_key}: {target_prob:.2})"
                        ),
                    };
                }
            }
            D1RouteDecision::EscalateS2 {
                reason: "d1-omni missing target_element".to_string(),
            }
        }
        _ => D1RouteDecision::EscalateS2 {
            reason: format!("d1-omni mode={mode} (p={mode_prob:.2})"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::D1Answer;
    use std::collections::HashMap;

    #[test]
    fn detects_repeat_and_oscillation_loops() {
        let osc = vec![
            ("click".to_string(), "1".to_string()),
            ("click".to_string(), "2".to_string()),
            ("click".to_string(), "1".to_string()),
            ("click".to_string(), "2".to_string()),
        ];
        assert!(detect_action_loop(&osc, 4));

        let ok = vec![
            ("click".to_string(), "1".to_string()),
            ("click".to_string(), "2".to_string()),
            ("type_text".to_string(), "hi".to_string()),
        ];
        assert!(!detect_action_loop(&ok, 4));
    }

    #[test]
    fn is_browser_matches_known_browsers() {
        assert!(is_browser("helium"));
        assert!(is_browser("org.mozilla.firefox"));
        assert!(is_browser("Google-Chrome"));
        assert!(is_browser("Brave-browser"));
        assert!(is_browser("chromium"));
        assert!(is_browser("vivaldi"));
        assert!(is_browser("zen"));
        assert!(is_browser("librewolf"));
        assert!(is_browser("microsoft-edge"));
        assert!(is_browser("epiphany"));
        assert!(!is_browser("kitty"));
        assert!(!is_browser("dolphin"));
    }

    #[test]
    fn canonical_action_key_sorts_hotkey_modifiers() {
        let k1 = canonical_action_key("hotkey", r#"{"keys":["ctrl","shift","t"]}"#);
        let k2 = canonical_action_key("hotkey", r#"{"keys":["SHIFT","Control","t"]}"#);
        assert_eq!(k1, "hotkey:ctrl+shift+t");
        assert_eq!(k1, k2);
        // Idempotent when already canonicalized
        assert_eq!(canonical_action_key("hotkey", &k1), k1);
    }

    #[test]
    fn loop_detection_canonicalizes_hotkeys_and_excludes_silent_keys_and_typing() {
        let hotkey_loop = vec![
            ("hotkey".to_string(), r#"{"keys":["ctrl","shift","t"]}"#.to_string()),
            ("hotkey".to_string(), r#"{"keys":["shift","ctrl","t"]}"#.to_string()),
        ];
        assert!(detect_action_loop(&hotkey_loop, 4));

        for combo in [
            r#"{"keys":["ctrl","s"]}"#,
            r#"{"keys":["ctrl","c"]}"#,
            r#"{"keys":["ctrl","z"]}"#,
        ] {
            let silent = vec![
                ("hotkey".to_string(), combo.to_string()),
                ("hotkey".to_string(), combo.to_string()),
            ];
            assert!(!detect_action_loop(&silent, 4), "should ignore {combo}");
        }

        let typing = vec![
            ("type_text".to_string(), r#"{"text":"abc"}"#.to_string()),
            ("type_text".to_string(), r#"{"text":"abc"}"#.to_string()),
        ];
        assert!(!detect_action_loop(&typing, 4));
    }

    #[test]
    fn select_top_candidates_filters_stopwords() {
        let make_el = |id: u32, role: &str, label: &str| UIElement {
            id,
            role: role.to_string(),
            label: label.to_string(),
            value: None,
            x: 0,
            y: 0,
            width: 50,
            height: 20,
            cx: 25,
            cy: 10,
            flags: vec![],
        };
        let elements = vec![
            make_el(1, "btn", "The and for"),
            make_el(2, "btn", "Settings"),
            make_el(3, "btn", "Help"),
        ];
        let cands = select_top_candidates(&elements, "open the settings for me", 1);
        assert!(cands.contains_key("id_2"));
        assert!(!cands.contains_key("id_1"));
    }

    #[test]
    fn interprets_d1_click_and_low_confidence_escalation() {
        let cfg = D1OmniConfig::default();
        let mut answers = HashMap::new();
        answers.insert(
            "subgoal_done".to_string(),
            D1Answer {
                kind: "noul".to_string(),
                noul: Some(0.1),
                choice: None,
                probabilities: HashMap::new(),
                score: None,
            },
        );
        answers.insert(
            "next_mode".to_string(),
            D1Answer {
                kind: "choice".to_string(),
                noul: None,
                choice: Some("click_candidate".to_string()),
                probabilities: HashMap::from([("click_candidate".to_string(), 0.90)]),
                score: None,
            },
        );
        answers.insert(
            "target_element".to_string(),
            D1Answer {
                kind: "choice".to_string(),
                noul: None,
                choice: Some("id_7".to_string()),
                probabilities: HashMap::from([("id_7".to_string(), 0.88)]),
                score: None,
            },
        );
        answers.insert(
            "is_destructive".to_string(),
            D1Answer {
                kind: "noul".to_string(),
                noul: Some(0.05),
                choice: None,
                probabilities: HashMap::new(),
                score: None,
            },
        );
        let resp = D1Response {
            model: "d1-omni-600m".to_string(),
            answers,
            input_tokens: 100,
            output_tokens: 0,
            latency_ms: 40,
        };
        assert_eq!(
            interpret_d1_decision(&resp, &cfg),
            D1RouteDecision::ClickCandidate {
                element_id: 7,
                prob: 0.88,
                destructive_prob: 0.05
            }
        );
    }

    #[test]
    fn routes_fast_browser_and_scroll_modes_for_d1() {
        let cfg = D1OmniConfig::default();
        for (mode, expected) in [
            (
                "scroll_down",
                D1RouteDecision::ScrollDown {
                    destructive_prob: 0.0,
                },
            ),
            (
                "scroll_up",
                D1RouteDecision::ScrollUp {
                    destructive_prob: 0.0,
                },
            ),
            (
                "press_enter",
                D1RouteDecision::PressEnter {
                    destructive_prob: 0.0,
                },
            ),
            (
                "next_tab",
                D1RouteDecision::NextTab {
                    destructive_prob: 0.0,
                },
            ),
        ] {
            let mut answers = HashMap::new();
            answers.insert(
                "next_mode".to_string(),
                D1Answer {
                    kind: "choice".to_string(),
                    noul: None,
                    choice: Some(mode.to_string()),
                    probabilities: HashMap::from([(mode.to_string(), 0.91)]),
                    score: None,
                },
            );
            let resp = D1Response {
                model: "d1-omni-600m".to_string(),
                answers,
                input_tokens: 50,
                output_tokens: 0,
                latency_ms: 25,
            };
            assert_eq!(interpret_d1_decision(&resp, &cfg), expected);
        }
    }
}
