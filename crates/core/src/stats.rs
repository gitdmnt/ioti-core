//! OWNER: StatsNotify. Recording (called by agent loop) and dashboard queries. Numbers only.

use router::{Message, Model, RequestMetrics};

use crate::agent::Attribution;
use crate::Core;

pub struct RequestRecord<'a> {
    pub thread_id: Option<i64>,
    pub attribution: &'a Attribution,
    pub model: &'a Model,
    /// The terminal assistant message (usage, stop_reason, error).
    pub message: &'a Message,
    pub metrics: &'a RequestMetrics,
    /// Estimated tokens per context section: system, tools, memory, history, tool_results.
    pub sections: &'a std::collections::BTreeMap<String, u64>,
    /// Frozen prefix section hashes sent with this request.
    pub prefix_hashes: &'a std::collections::BTreeMap<String, String>,
}

/// Returns the request row id. Computes cost_no_cache and cache_break (vs. the previous request on the thread).
pub fn record_request(core: &Core, r: &RequestRecord) -> anyhow::Result<i64> {
    let _ = (core, r.thread_id);
    todo!("StatsNotify")
}

pub struct ToolRecord<'a> {
    pub request_id: Option<i64>,
    pub thread_id: i64,
    pub issue_id: Option<i64>,
    pub tool: &'a str,
    pub duration_ms: u64,
    pub is_error: bool,
    pub args_chars: usize,
    pub result_chars: usize,
    pub truncated: bool,
}

pub fn record_tool(core: &Core, r: &ToolRecord) -> anyhow::Result<()> {
    let _ = (core, r.tool);
    todo!("StatsNotify")
}

/// memory_ops row: op add|replace|remove|search_hit|search_miss|compaction
pub fn record_memory_op(core: &Core, bot_id: Option<i64>, op: &str, layer: Option<&str>, n: i64) -> anyhow::Result<()> {
    let _ = (core, bot_id, op, layer, n);
    todo!("StatsNotify")
}

/// Called by CoreIssues on every issue state change (feeds success rate, time-to-done, interventions).
pub fn record_issue_transition(core: &Core, issue_id: i64, project_id: i64, from: Option<&str>, to: &str) -> anyhow::Result<()> {
    let _ = (core, issue_id, project_id, from, to);
    todo!("StatsNotify")
}
