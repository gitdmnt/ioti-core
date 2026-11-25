//! OWNER: StatsNotify. Recording (called by agent loop) and dashboard queries. Numbers only.

use std::collections::BTreeMap;

use router::{Message, Model, RequestMetrics, StopReason, Usage};
use rusqlite::OptionalExtension;
use rusqlite::types::Value;
use serde::{Deserialize, Serialize};

use crate::agent::Attribution;
use crate::{Core, now_ms};

/// Order in which providers serialize prompt sections; the first changed one is what broke the cache.
/// Keys not listed here are compared afterwards in name order.
const SECTION_ORDER: &[&str] = &["tools", "system", "memory", "history", "tool_results"];

pub struct RequestRecord<'a> {
    pub thread_id: Option<i64>,
    pub attribution: &'a Attribution,
    pub model: &'a Model,
    /// The terminal assistant message (usage, stop_reason, error).
    pub message: &'a Message,
    pub metrics: &'a RequestMetrics,
    /// Estimated tokens per context section: system, tools, memory, history, tool_results.
    pub sections: &'a BTreeMap<String, u64>,
    /// Frozen prefix section hashes sent with this request.
    pub prefix_hashes: &'a BTreeMap<String, String>,
}

/// Returns the request row id. Computes cost_no_cache and cache_break (vs. the previous request on the thread).
pub fn record_request(core: &Core, r: &RequestRecord) -> anyhow::Result<i64> {
    let (usage, stop_reason) = match r.message {
        Message::Assistant { usage, stop_reason, .. } => (*usage, *stop_reason),
        _ => anyhow::bail!("record_request: message is not an assistant message"),
    };
    let rates = r.model.cost;
    let cost_no_cache = cost_no_cache(&usage, rates.input);
    let error_kind = error_kind(stop_reason, r.metrics.http_status);
    let stop = serde_json::to_value(stop_reason)?.as_str().unwrap_or_default().to_owned();
    let sections = serde_json::to_string(r.sections)?;
    let hashes = serde_json::to_string(r.prefix_hashes)?;

    core.db.with(|c| {
        let tx = c.transaction()?;
        let mut epoch = None;
        let mut cache_break = None;
        let mut miss_cost = 0.0;
        if let Some(tid) = r.thread_id {
            epoch = tx.query_row("SELECT epoch FROM threads WHERE id = ?1", [tid], |row| row.get::<_, i64>(0)).optional()?;
            let prev: Option<(String, i64, i64)> = tx
                .query_row(
                    "SELECT prefix_hashes, cache_read_tokens, cache_write_tokens FROM requests WHERE thread_id = ?1 ORDER BY id DESC LIMIT 1",
                    [tid],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((prev_hashes, prev_read, prev_write)) = prev {
                let prev_hashes: BTreeMap<String, String> = serde_json::from_str(&prev_hashes).unwrap_or_default();
                cache_break = first_changed_section(&prev_hashes, r.prefix_hashes);
                miss_cost = cache_miss_cost(&usage, (prev_read + prev_write) as u64, rates);
            }
        }
        tx.execute(
            "INSERT INTO requests (ts, thread_id, epoch, thread_kind, bot_id, project_id, issue_id, provider, model, api,
                stop_reason, error_kind, http_status, retries, duration_ms, ttft_ms,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache,
                context_window, sections, prefix_hashes, cache_break, cache_miss_cost)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31)",
            rusqlite::params![
                now_ms(),
                r.thread_id,
                epoch,
                r.attribution.thread_kind,
                r.attribution.bot_id,
                r.attribution.project_id,
                r.attribution.issue_id,
                r.model.provider,
                r.model.id,
                r.model.api,
                stop,
                error_kind,
                r.metrics.http_status,
                r.metrics.retries,
                r.metrics.duration_ms as i64,
                r.metrics.ttft_ms.map(|v| v as i64),
                usage.input as i64,
                usage.output as i64,
                usage.cache_read as i64,
                usage.cache_write as i64,
                usage.cost.input,
                usage.cost.output,
                usage.cost.cache_read,
                usage.cost.cache_write,
                usage.cost.total,
                cost_no_cache,
                r.model.context_window as i64,
                sections,
                hashes,
                cache_break,
                miss_cost,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    })
}

/// Prompt tokens (fresh + cache read + cache write) at the plain input rate, plus actual output cost.
fn cost_no_cache(u: &Usage, input_rate_per_m: f64) -> f64 {
    (u.input + u.cache_read + u.cache_write) as f64 * input_rate_per_m / 1e6 + u.cost.output
}

/// Tokens the previous request left in the cache but this one did not read, priced as the
/// difference between what they cost now (cache write or plain input) and a cache read.
fn cache_miss_cost(u: &Usage, prev_cached: u64, rates: router::ModelCost) -> f64 {
    let missed = prev_cached.saturating_sub(u.cache_read).min(u.input + u.cache_write);
    let rate = if u.cache_write > 0 { rates.cache_write } else { rates.input };
    missed as f64 * (rate - rates.cache_read).max(0.0) / 1e6
}

fn first_changed_section(prev: &BTreeMap<String, String>, cur: &BTreeMap<String, String>) -> Option<String> {
    let extra = prev.keys().chain(cur.keys()).filter(|k| !SECTION_ORDER.contains(&k.as_str()));
    let mut extra: Vec<&String> = extra.collect();
    extra.sort();
    extra.dedup();
    SECTION_ORDER
        .iter()
        .copied()
        .chain(extra.into_iter().map(String::as_str))
        .find(|k| prev.get(*k) != cur.get(*k))
        .map(str::to_owned)
}

fn error_kind(stop: StopReason, http_status: Option<u16>) -> Option<&'static str> {
    match stop {
        StopReason::Aborted => Some("aborted"),
        StopReason::Error => Some(match http_status {
            Some(429) => "http_429",
            Some(500..=599) => "http_5xx",
            Some(401 | 403) => "auth",
            None => "network",
            Some(_) => "other",
        }),
        _ => None,
    }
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
    core.db.with(|c| {
        c.execute(
            "INSERT INTO tool_calls (ts, request_id, thread_id, issue_id, tool, duration_ms, is_error, args_chars, result_chars, truncated)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                now_ms(),
                r.request_id,
                r.thread_id,
                r.issue_id,
                r.tool,
                r.duration_ms as i64,
                r.is_error,
                r.args_chars as i64,
                r.result_chars as i64,
                r.truncated
            ],
        )?;
        Ok(())
    })
}

/// memory_ops row: op add|replace|remove|search_hit|search_miss|compaction
pub fn record_memory_op(core: &Core, bot_id: Option<i64>, op: &str, layer: Option<&str>, n: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "INSERT INTO memory_ops (ts, bot_id, op, layer, n) VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![now_ms(), bot_id, op, layer, n],
        )?;
        Ok(())
    })
}

/// Called by CoreIssues on every issue state change (feeds success rate, time-to-done, interventions).
pub fn record_issue_transition(core: &Core, issue_id: i64, project_id: i64, from: Option<&str>, to: &str) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "INSERT INTO issue_transitions (ts, issue_id, project_id, from_state, to_state) VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![now_ms(), issue_id, project_id, from, to],
        )?;
        Ok(())
    })
}
