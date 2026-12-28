//! Prefix-cache-preserving 3-message prompt builder and history trimmer.
//!
//! - Message 0: 100% immutable system prompt (byte-identical every turn).
//! - Message 1: Semi-stable GOAL + PLAN + HINTS.
//! - Message 2: Ephemeral tail with rolling RECENT_ACTIONS (<= limit) + ONLY the latest UI-DSL
//!   (plus at most 1 screenshot when vision fallback is active). Old snapshots/screenshots are stripped.

use crate::types::{ActionLogEntry, Subgoal, SubgoalStatus, VisionFrame};
use serde_json::{json, Value};

pub struct PromptHistoryBuilder {
    action_log_limit: usize,
}

impl PromptHistoryBuilder {
    pub fn new(action_log_limit: usize) -> Self {
        Self { action_log_limit }
    }

    pub fn build_messages(
        &self,
        system_prompt: &str,
        goal: &str,
        subgoals: &[Subgoal],
        hints: &str,
        action_log: &[ActionLogEntry],
        current_ui_dsl: &str,
        vision_frame: Option<&VisionFrame>,
    ) -> Vec<Value> {
        let msg0 = json!({
            "role": "system",
            "content": system_prompt
        });

        let mut plan_block = String::new();
        if subgoals.is_empty() {
            plan_block.push_str("- [ACTIVE] direct: Complete GOAL directly\n");
        } else {
            for sg in subgoals {
                let tag = match sg.status {
                    SubgoalStatus::Done => "DONE",
                    SubgoalStatus::Active => "ACTIVE",
                    SubgoalStatus::Pending => "PENDING",
                };
                plan_block.push_str(&format!(
                    "- [{}] {}: {} (done_when: {})\n",
                    tag, sg.id, sg.description, sg.done_when
                ));
            }
        }
        let hints_str = if hints.trim().is_empty() {
            "none"
        } else {
            hints.trim()
        };
        let msg1 = json!({
            "role": "user",
            "content": format!("GOAL: {goal}\nPLAN:\n{plan_block}HINTS: {hints_str}")
        });

        let start = action_log.len().saturating_sub(self.action_log_limit);
        let recent_lines: Vec<String> = action_log[start..]
            .iter()
            .map(|e| {
                format!(
                    "{}|{:?}|{}|{}|{}",
                    e.step, e.tier, e.action_summary, e.result, e.diff_summary
                )
            })
            .collect();
        let recent_block = if recent_lines.is_empty() {
            "none".to_string()
        } else {
            recent_lines.join("\n")
        };

        let tail_text = format!(
            "RECENT_ACTIONS (last <= {}):\n{recent_block}\nCURRENT_SCREEN:\n{current_ui_dsl}",
            self.action_log_limit
        );

        let msg2 = if let Some(frame) = vision_frame {
            json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": tail_text },
                    { "type": "image_url", "image_url": { "url": frame.data_uri } }
                ]
            })
        } else {
            json!({
                "role": "user",
                "content": tail_text
            })
        };

        vec![msg0, msg1, msg2]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::prompts::QWEN4_FAST_SYSTEM_PROMPT;
    use crate::types::TierName;

    #[test]
    fn keeps_message0_identical_and_strips_old_snapshots() {
        let builder = PromptHistoryBuilder::new(2);
        let log = vec![
            ActionLogEntry {
                step: 1,
                tier: TierName::D1Omni,
                action_summary: "click(id=1)".to_string(),
                result: "OK".to_string(),
                diff_summary: "ui=CHANGED(+1,-0)".to_string(),
            },
            ActionLogEntry {
                step: 2,
                tier: TierName::D1Omni,
                action_summary: "click(id=2)".to_string(),
                result: "OK".to_string(),
                diff_summary: "ui=CHANGED(+2,-1)".to_string(),
            },
            ActionLogEntry {
                step: 3,
                tier: TierName::Qwen4Fast,
                action_summary: "type_text('hi')".to_string(),
                result: "OK".to_string(),
                diff_summary: "ui=CHANGED(+0,-0,val=1)".to_string(),
            },
        ];

        let m_turn1 = builder.build_messages(
            QWEN4_FAST_SYSTEM_PROMPT,
            "Open Settings",
            &[],
            "",
            &log[..1],
            "OLD_SNAPSHOT_TOKEN",
            None,
        );
        let m_turn2 = builder.build_messages(
            QWEN4_FAST_SYSTEM_PROMPT,
            "Open Settings",
            &[],
            "",
            &log,
            "NEW_SNAPSHOT_TOKEN",
            None,
        );

        assert_eq!(m_turn1[0], m_turn2[0]);
        assert_eq!(m_turn1[1], m_turn2[1]);
        let tail2 = m_turn2[2]["content"].as_str().unwrap();
        assert!(!tail2.contains("OLD_SNAPSHOT_TOKEN"));
        assert!(tail2.contains("NEW_SNAPSHOT_TOKEN"));
        // Action log capped to last 2 steps (step 1 trimmed)
        assert!(!tail2.contains("1|D1Omni"));
        assert!(tail2.contains("3|Qwen4Fast"));
    }
}
