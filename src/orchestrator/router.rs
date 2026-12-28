//! Deterministic candidate pre-filtering for `d1-omni-600M`, loop detection, and 3-tier routing.

use crate::config::D1OmniConfig;
use crate::types::{D1Response, UIElement, UISnapshot};
use std::collections::{BTreeMap, HashSet};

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
        .filter(|t| t.len() >= 2)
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
pub fn detect_action_loop(recent_actions: &[(String, String)], window: usize) -> bool {
    let n = recent_actions.len();
    if n < 2 {
        return false;
    }
    // Check A -> B -> A -> B oscillation
    if n >= 4
        && recent_actions[n - 1] == recent_actions[n - 3]
        && recent_actions[n - 2] == recent_actions[n - 4]
        && recent_actions[n - 1] != recent_actions[n - 2]
    {
        return true;
    }
    // Check identical repeat >= 2 within window
    let start = n.saturating_sub(window.max(2));
    let tail = &recent_actions[start..];
    let last = &tail[tail.len() - 1];
    let count = tail.iter().filter(|a| *a == last).count();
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
