//! Deterministic action risk classification (`LOW`, `MEDIUM`, `HIGH`, `BLOCKED`) and secret redaction.

use crate::actuation::keycodes::is_terminal_class;
use crate::config::SecurityConfig;
use crate::types::{RiskLevel, ToolCall, UISnapshot};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

fn high_risk_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(pay|purchase|checkout|place order|send|publish|submit|delete|remove|erase|uninstall|grant|allow|authorize|confirm payment|wire|transfer)\b",
        )
        .unwrap()
    })
}

fn blocked_cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(rm\s+-rf|mkfs|dd\s+if=|shutdown|reboot|chmod\s+-R\s+777\s+/)").unwrap()
    })
}

fn blocked_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(format disk|delete account)\b").unwrap())
}

pub fn classify_risk(
    action: &ToolCall,
    snapshot: &UISnapshot,
    cfg: &SecurityConfig,
    d1_destructive_prob: f64,
    destructive_threshold: f64,
    allow_destructive: bool,
) -> (RiskLevel, String) {
    let tool = action.tool.as_str();
    let app = snapshot.window.app_class.as_str();

    if tool == "type_text" {
        let text = action
            .args
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(eid) = action.args.get("element_id").and_then(|v| v.as_u64()) {
            if let Some(el) = snapshot.get_element(eid as u32) {
                if el.role == "password" || el.flags.iter().any(|f| f == "password") {
                    return (
                        RiskLevel::Blocked,
                        "Typing directly into password field is blocked".to_string(),
                    );
                }
            }
        }
        if !allow_destructive && blocked_cmd_re().is_match(text) {
            return (
                RiskLevel::Blocked,
                "Blocked destructive shell command pattern".to_string(),
            );
        }
        let submit = action
            .args
            .get("press_enter")
            .or_else(|| action.args.get("submit"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_terminal_class(app) && submit {
            return (
                RiskLevel::High,
                format!("Submitting command in terminal ({app})"),
            );
        }
        if d1_destructive_prob >= destructive_threshold {
            return (
                RiskLevel::High,
                format!("d1-omni flagged destructive risk ({d1_destructive_prob:.2})"),
            );
        }
        return (RiskLevel::Medium, "Text entry".to_string());
    }

    if tool == "launch_app" {
        let cmd = action
            .args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !allow_destructive && blocked_cmd_re().is_match(cmd) {
            return (
                RiskLevel::Blocked,
                "Blocked destructive command in launch_app".to_string(),
            );
        }
        let bin = cmd.split_whitespace().next().unwrap_or("").to_lowercase();
        if !cfg.allowed_apps.iter().any(|a| a.eq_ignore_ascii_case(&bin)) {
            return (
                RiskLevel::High,
                format!("App {bin:?} is outside security.allowed_apps"),
            );
        }
        return (RiskLevel::Medium, "Allowlisted app launch".to_string());
    }

    if tool == "click" {
        if let Some(eid) = action.args.get("element_id").and_then(|v| v.as_u64()) {
            if let Some(el) = snapshot.get_element(eid as u32) {
                if !allow_destructive && blocked_label_re().is_match(&el.label) {
                    return (
                        RiskLevel::Blocked,
                        format!("Blocked destructive button {:?}", el.label),
                    );
                }
                if high_risk_label_re().is_match(&el.label) {
                    return (
                        RiskLevel::High,
                        format!("High-risk button label {:?}", el.label),
                    );
                }
            }
        } else {
            // Coordinate click without AT-SPI2 grounding
            if d1_destructive_prob >= destructive_threshold {
                return (
                    RiskLevel::High,
                    format!("d1-omni flagged destructive visual click ({d1_destructive_prob:.2})"),
                );
            }
            return (RiskLevel::Medium, "Visual coordinate click".to_string());
        }
    }

    if tool == "hotkey" && is_terminal_class(app) {
        if let Some(keys) = action.args.get("keys").and_then(|v| v.as_array()) {
            let has_enter = keys.iter().any(|k| {
                k.as_str()
                    .map(|s| s.eq_ignore_ascii_case("enter") || s.eq_ignore_ascii_case("return"))
                    .unwrap_or(false)
            });
            if has_enter {
                return (RiskLevel::High, "Pressing Enter in terminal".to_string());
            }
        }
    }

    if d1_destructive_prob >= destructive_threshold {
        return (
            RiskLevel::High,
            format!("d1-omni flagged destructive risk ({d1_destructive_prob:.2})"),
        );
    }

    if tool == "focus_window" {
        return (RiskLevel::Medium, "Window focus change".to_string());
    }

    (RiskLevel::Low, "Standard UI action".to_string())
}

pub fn redact_action_for_log(action: &ToolCall, snapshot: &UISnapshot) -> Value {
    let mut cloned = serde_json::to_value(action).unwrap_or(Value::Null);
    if action.tool == "type_text" {
        let is_pw = action
            .args
            .get("element_id")
            .and_then(|v| v.as_u64())
            .and_then(|eid| snapshot.get_element(eid as u32))
            .is_some_and(|el| el.role == "password" || el.flags.iter().any(|f| f == "password"));
        if is_pw {
            if let Some(obj) = cloned.get_mut("args").and_then(|a| a.as_object_mut()) {
                obj.insert("text".to_string(), Value::String("***REDACTED***".to_string()));
            }
        }
    }
    cloned
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CompositorType, UIElement, WindowInfo};
    use serde_json::json;

    fn snap_with_elements(app: &str, elements: Vec<UIElement>) -> UISnapshot {
        UISnapshot {
            snapshot_id: "s1".to_string(),
            window: WindowInfo {
                compositor: CompositorType::Hyprland,
                window_id: "0x1".to_string(),
                pid: 1,
                app_class: app.to_string(),
                title: "Test".to_string(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale: 1.0,
                monitor_name: "DP-1".to_string(),
                monitor_x: 0,
                monitor_y: 0,
                monitor_width: 1920,
                monitor_height: 1080,
                is_fullscreen: false,
            },
            elements,
            context: vec![],
            ui_dsl: String::new(),
            ui_hash: "12345678".to_string(),
            truncated: false,
            a11y_available: true,
            coord_space: "desktop_global".to_string(),
            extract_ms: 5,
        }
    }

    #[test]
    fn classifies_blocked_high_and_low_actions() {
        let cfg = SecurityConfig::default();
        let snap = snap_with_elements(
            "firefox",
            vec![
                UIElement {
                    id: 1,
                    role: "password".to_string(),
                    label: "Password".to_string(),
                    value: None,
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 30,
                    cx: 50,
                    cy: 15,
                    flags: vec!["password".to_string()],
                },
                UIElement {
                    id: 2,
                    role: "btn".to_string(),
                    label: "Delete Repository".to_string(),
                    value: None,
                    x: 0,
                    y: 40,
                    width: 100,
                    height: 30,
                    cx: 50,
                    cy: 55,
                    flags: vec![],
                },
                UIElement {
                    id: 3,
                    role: "btn".to_string(),
                    label: "Settings".to_string(),
                    value: None,
                    x: 0,
                    y: 80,
                    width: 100,
                    height: 30,
                    cx: 50,
                    cy: 95,
                    flags: vec![],
                },
            ],
        );

        let pw_act = ToolCall {
            tool: "type_text".to_string(),
            args: json!({"element_id": 1, "text": "secret"}),
        };
        assert_eq!(classify_risk(&pw_act, &snap, &cfg, 0.0, 0.65, false).0, RiskLevel::Blocked);
        assert_eq!(redact_action_for_log(&pw_act, &snap)["args"]["text"], "***REDACTED***");

        let del_act = ToolCall {
            tool: "click".to_string(),
            args: json!({"element_id": 2}),
        };
        assert_eq!(classify_risk(&del_act, &snap, &cfg, 0.0, 0.65, false).0, RiskLevel::High);

        let ok_act = ToolCall {
            tool: "click".to_string(),
            args: json!({"element_id": 3}),
        };
        assert_eq!(classify_risk(&ok_act, &snap, &cfg, 0.0, 0.65, false).0, RiskLevel::Low);
        assert_eq!(classify_risk(&ok_act, &snap, &cfg, 0.80, 0.65, false).0, RiskLevel::High);
    }
}
