//! Structured JSONL audit trace writer and run telemetry summary.

use crate::config::expand_tilde;
use crate::types::{RiskLevel, TierName};
use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceRecord {
    pub run_id: String,
    pub step: usize,
    pub ts_ms: u64,
    pub tier: TierName,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub perceive_ms: u64,
    pub infer_ms: u64,
    pub act_ms: u64,
    pub settle_ms: u64,
    pub ui_hash_before: String,
    pub ui_hash_after: String,
    pub ui_changed: bool,
    pub vision_used: bool,
    pub action: Value,
    pub risk: RiskLevel,
    pub result: String,
    pub escalation_reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RunSummary {
    pub total_steps: usize,
    pub d1_steps: usize,
    pub qwen4_fast_steps: usize,
    pub qwen4_smart_steps: usize,
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub prefix_cache_hit_rate: f64,
}

pub struct TraceLogger {
    run_id: String,
    path: PathBuf,
    summary: RunSummary,
}

impl TraceLogger {
    pub fn new(trace_dir: &str) -> Result<Self> {
        let dir = expand_tilde(trace_dir);
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed creating trace dir {}", dir.display()))?;
        let short_id = &uuid::Uuid::new_v4().to_string()[..6];
        let run_id = format!("{}_{}", Utc::now().format("%Y%m%d_%H%M%S"), short_id);
        let path = dir.join(format!("{run_id}.jsonl"));
        Ok(Self {
            run_id,
            path,
            summary: RunSummary::default(),
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn log_step(&mut self, record: &TraceRecord) -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("Failed opening trace file {}", self.path.display()))?;
        let line = serde_json::to_string(record)?;
        writeln!(f, "{line}")?;

        self.summary.total_steps += 1;
        match record.tier {
            TierName::D1Omni => self.summary.d1_steps += 1,
            TierName::Qwen4Fast => self.summary.qwen4_fast_steps += 1,
            TierName::Qwen4Smart | TierName::Qwen4Xhigh => self.summary.qwen4_smart_steps += 1,
        }
        self.summary.total_prompt_tokens += record.prompt_tokens;
        self.summary.total_cached_tokens += record.cached_tokens;
        if self.summary.total_prompt_tokens > 0 {
            self.summary.prefix_cache_hit_rate = self.summary.total_cached_tokens as f64
                / self.summary.total_prompt_tokens as f64;
        }
        Ok(())
    }

    pub fn summary(&self) -> &RunSummary {
        &self.summary
    }
}
