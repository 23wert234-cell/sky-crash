//! Canonical data contracts shared across all Sky Crash Rust modules.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompositorType {
    Hyprland,
    KdePlasma,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TierName {
    D1Omni,
    Qwen4Fast,
    Qwen4Smart,
    Qwen4Xhigh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl Default for MouseButton {
    fn default() -> Self {
        Self::Left
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub compositor: CompositorType,
    pub window_id: String,
    pub pid: u32,
    pub app_class: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default = "default_monitor_name")]
    pub monitor_name: String,
    #[serde(default)]
    pub monitor_x: i32,
    #[serde(default)]
    pub monitor_y: i32,
    #[serde(default = "default_monitor_w")]
    pub monitor_width: i32,
    #[serde(default = "default_monitor_h")]
    pub monitor_height: i32,
    #[serde(default)]
    pub is_fullscreen: bool,
}

fn default_scale() -> f64 {
    1.0
}
fn default_monitor_name() -> String {
    "default".to_string()
}
fn default_monitor_w() -> i32 {
    1920
}
fn default_monitor_h() -> i32 {
    1080
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UIElement {
    pub id: u32,
    pub role: String,
    pub label: String,
    pub value: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub cx: i32,
    pub cy: i32,
    #[serde(default)]
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextItem {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UISnapshot {
    pub snapshot_id: String,
    pub window: WindowInfo,
    #[serde(default)]
    pub elements: Vec<UIElement>,
    #[serde(default)]
    pub context: Vec<ContextItem>,
    #[serde(default)]
    pub ui_dsl: String,
    #[serde(default)]
    pub ui_hash: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default = "default_true")]
    pub a11y_available: bool,
    #[serde(default = "default_coord_space")]
    pub coord_space: String,
    #[serde(default)]
    pub extract_ms: u64,
}

fn default_true() -> bool {
    true
}
fn default_coord_space() -> String {
    "unknown".to_string()
}

impl UISnapshot {
    pub fn get_element(&self, element_id: u32) -> Option<&UIElement> {
        self.elements.iter().find(|e| e.id == element_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UIDiff {
    pub changed: bool,
    pub window_changed: bool,
    pub added_count: usize,
    pub removed_count: usize,
    pub value_changed_count: usize,
}

impl UIDiff {
    pub fn to_compact_string(&self) -> String {
        if !self.changed {
            return "ui=UNCHANGED".to_string();
        }
        let mut parts = vec![
            format!("+{}", self.added_count),
            format!("-{}", self.removed_count),
        ];
        if self.value_changed_count > 0 {
            parts.push(format!("val={}", self.value_changed_count));
        }
        if self.window_changed {
            parts.push("win".to_string());
        }
        format!("ui=CHANGED({})", parts.join(","))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubgoalStatus {
    #[serde(alias = "todo", alias = "queued")]
    Pending,
    #[serde(alias = "in_progress", alias = "running")]
    Active,
    #[serde(alias = "completed", alias = "complete", alias = "finished")]
    Done,
}

impl Default for SubgoalStatus {
    fn default() -> Self {
        Self::Pending
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subgoal {
    pub id: String,
    pub description: String,
    pub target_app: Option<String>,
    pub done_when: String,
    #[serde(default = "default_max_s1_steps")]
    pub max_s1_steps: usize,
    #[serde(default)]
    pub status: SubgoalStatus,
}

fn default_max_s1_steps() -> usize {
    8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RecoveryStrategy {
    DelegateS1,
    ExecuteOneThenS1,
    Complete,
    Abort,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryPlan {
    pub diagnosis: String,
    pub strategy: RecoveryStrategy,
    pub override_action: Option<ToolCall>,
    #[serde(default)]
    pub subgoals: Vec<Subgoal>,
    #[serde(default)]
    pub hints_for_s1: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionLogEntry {
    pub step: usize,
    pub tier: TierName,
    pub action_summary: String,
    pub result: String,
    pub diff_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisionFrame {
    pub jpeg_b64: String,
    pub data_uri: String,
    pub orig_width: u32,
    pub orig_height: u32,
    pub scaled_width: u32,
    pub scaled_height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub logical_width: i32,
    pub logical_height: i32,
    pub capture_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct D1Answer {
    #[serde(rename = "type")]
    pub kind: String,
    pub noul: Option<f64>,
    pub choice: Option<String>,
    #[serde(default)]
    pub probabilities: HashMap<String, f64>,
    pub score: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct D1Response {
    pub model: String,
    pub answers: HashMap<String, D1Answer>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LLMUsage {
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub latency_ms: u64,
}
