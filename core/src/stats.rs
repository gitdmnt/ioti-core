//! OWNER: Stats. Recording (called by the agent loop) and the quota left (design-crate-split 5.9). Numbers
//! only. The dashboard queries, the budgets and the OTLP export are the ioti app's.

use std::collections::BTreeMap;

use ioti_router::{Message, Model, RequestMetrics, StopReason, Usage};
use rusqlite::OptionalExtension;
use rusqlite::types::Value;
use serde::{Deserialize, Serialize};

use crate::agent::Attribution;
use crate::{Core, now_ms};

/// Order in which providers serialize prompt sections; the first changed one is what broke the cache.
/// Keys not listed here are compared afterwards in name order.
const SECTION_ORDER: &[&str] = &[
    "tools",
    "system",
    "soul",
    "user",
    "skills",
    "memory",
    "history",
    "tool_results",
];

/// Rate-limit header key prefix -> dimension name reported by `rate_limits`.
pub const RATE_LIMIT_DIMENSIONS: &[(&str, &str)] = &[
    ("requests", "requests"),
    ("tokens", "tokens"),
    ("input-tokens", "input_tokens"),
    ("output-tokens", "output_tokens"),
];

/// Whether `key` is in the shared rate-limit key contract (`<prefix>-limit|remaining|reset`).
fn is_rate_limit_key(key: &str) -> bool {
    key.rsplit_once('-').is_some_and(|(prefix, suffix)| {
        matches!(suffix, "limit" | "remaining" | "reset")
            && RATE_LIMIT_DIMENSIONS.iter().any(|(p, _)| *p == prefix)
    })
}

pub struct RequestRecord<'a> {
    pub thread_id: Option<i64>,
    pub attribution: &'a Attribution,
    pub model: &'a Model,
    /// The terminal assistant message (usage, stop_reason, error).
    pub message: &'a Message,
    pub metrics: &'a RequestMetrics,
    /// Estimated tokens per context section: system, soul, user, tools, memory, history, tool_results.
    pub sections: &'a BTreeMap<String, u64>,
    /// Frozen prefix section hashes sent with this request.
    pub prefix_hashes: &'a BTreeMap<String, String>,
}

/// Returns the request row id. Computes cost_no_cache and cache_break (vs. the previous request on the thread).
pub fn record_request(core: &Core, r: &RequestRecord) -> anyhow::Result<i64> {
    let (usage, stop_reason) = match r.message {
        Message::Assistant {
            usage, stop_reason, ..
        } => (*usage, *stop_reason),
        _ => anyhow::bail!("record_request: message is not an assistant message"),
    };
    let prompt_tokens = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    let rates = ioti_router::catalog::cost_for_prompt(r.model, prompt_tokens);
    let cost_no_cache = cost_no_cache(&usage, rates.input);
    let error_kind = error_kind(stop_reason, r.metrics.http_status);
    let stop = serde_json::to_value(stop_reason)?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let sections = serde_json::to_string(r.sections)?;
    let hashes = serde_json::to_string(r.prefix_hashes)?;

    let ts = now_ms();
    core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut epoch = None;
        let mut cache_break = None;
        let mut miss_cost = Some(0.0);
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
        let amounts = [usage.cost.input, usage.cost.output, usage.cost.cache_read, usage.cost.cache_write,
            usage.cost.total, cost_no_cache, miss_cost];
        let known = amounts.iter().enumerate().fold(0_i64, |mask, (i, v)| mask | ((v.is_some() as i64) << i));
        tx.execute(
            "INSERT INTO requests (ts, thread_id, epoch, thread_kind, scope_kind, scope_id, provider, model, api,
                stop_reason, error_kind, http_status, retries, duration_ms, ttft_ms,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache,
                context_window, sections, prefix_hashes, cache_break, cache_miss_cost, cost_known)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31)",
            rusqlite::params![
                ts, r.thread_id, epoch, r.attribution.thread_kind,
                r.attribution.scope.map(|s| s.kind), r.attribution.scope.map(|s| s.id),
                r.model.provider, r.model.id, r.model.api, stop, error_kind,
                r.metrics.http_status, r.metrics.retries, r.metrics.duration_ms as i64,
                r.metrics.ttft_ms.map(|v| v as i64), usage.input as i64, usage.output as i64,
                usage.cache_read as i64, usage.cache_write as i64,
                amounts[0].unwrap_or_default(), amounts[1].unwrap_or_default(),
                amounts[2].unwrap_or_default(), amounts[3].unwrap_or_default(),
                amounts[4].unwrap_or_default(), amounts[5].unwrap_or_default(),
                r.model.context_window as i64, sections, hashes, cache_break,
                amounts[6].unwrap_or_default(), known,
            ],
        )?;
        let id = tx.last_insert_rowid();
        if !r.metrics.rate_limit.is_empty() {
            let mut st = tx.prepare_cached(
                "INSERT INTO rate_limit_snapshots (provider, model, key, ts, value) VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT (provider, model, key) DO UPDATE SET ts = excluded.ts, value = excluded.value",
            )?;
            for (key, value) in &r.metrics.rate_limit {
                let Ok(value) = value.parse::<i64>() else { continue };
                if is_rate_limit_key(key) {
                    st.execute(rusqlite::params![r.model.provider, r.model.id, key, ts, value])?;
                }
            }
        }
        tx.commit()?;
        Ok(id)
    })
    .inspect(|_| {
        if let Err(e) = record_quota_headers(core, &r.metrics.quota) {
            tracing::warn!("quota headers: {e:#}");
        }
    })
}

/// Prompt tokens (fresh + cache read + cache write) at the plain input rate, plus actual output cost.
fn cost_no_cache(u: &Usage, input_rate_per_m: f64) -> Option<f64> {
    u.cost.input?;
    u.cost.cache_read?;
    u.cost.cache_write?;
    let prompt = u
        .input
        .saturating_add(u.cache_read)
        .saturating_add(u.cache_write);
    if prompt > 0 && input_rate_per_m <= 0.0 {
        return None;
    }
    u.cost
        .output
        .map(|output| prompt as f64 * input_rate_per_m / 1e6 + output)
}

/// Tokens the previous request left in the cache but this one did not read, priced as the
/// difference between what they cost now (cache write or plain input) and a cache read.
fn cache_miss_cost(u: &Usage, prev_cached: u64, rates: ioti_router::ModelCost) -> Option<f64> {
    u.cost.input?;
    u.cost.cache_read?;
    u.cost.cache_write?;
    let missed = prev_cached
        .saturating_sub(u.cache_read)
        .min(u.input + u.cache_write);
    let rate = if u.cache_write > 0 {
        rates.cache_write
    } else {
        rates.input
    };
    if missed == 0 {
        Some(0.0)
    } else if rate <= 0.0 || rates.cache_read <= 0.0 {
        None
    } else {
        Some(missed as f64 * (rate - rates.cache_read).max(0.0) / 1e6)
    }
}

fn first_changed_section(
    prev: &BTreeMap<String, String>,
    cur: &BTreeMap<String, String>,
) -> Option<String> {
    let extra = prev
        .keys()
        .chain(cur.keys())
        .filter(|k| !SECTION_ORDER.contains(&k.as_str()));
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
    pub tool: &'a str,
    pub duration_ms: u64,
    pub is_error: bool,
    pub args_chars: usize,
    pub result_chars: usize,
    pub truncated: bool,
    /// Peak resident memory in bytes of the processes the call started (`agent::record_peak_rss`); None: none.
    pub peak_rss_bytes: Option<u64>,
}

pub fn record_tool(core: &Core, r: &ToolRecord) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "INSERT INTO tool_calls (ts, request_id, thread_id, tool, duration_ms, is_error, args_chars, result_chars,
                truncated, peak_rss_bytes)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                now_ms(),
                r.request_id,
                r.thread_id,
                r.tool,
                r.duration_ms as i64,
                r.is_error,
                r.args_chars as i64,
                r.result_chars as i64,
                r.truncated,
                r.peak_rss_bytes.map(|b| b as i64)
            ],
        )?;
        Ok(())
    })
}

/// How often `Core::open` records the app's resident memory and the agent loops running (`record_process_sample`).
pub const SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// The agent loops running now (`agent::run`), with the size of their message history: what a process sample
/// records. One per Core (`Core::state`).
#[derive(Default)]
pub struct RunningAgents(std::sync::Mutex<BTreeMap<i64, u64>>);

impl RunningAgents {
    /// Adds the loop of `thread_id` until the guard is dropped.
    pub(crate) fn enter(self: &std::sync::Arc<Self>, thread_id: i64) -> RunningGuard {
        self.lock().insert(thread_id, 0);
        RunningGuard(self.clone(), thread_id)
    }

    /// The history of the loop of `thread_id` is now `bytes` long.
    pub(crate) fn set_history(&self, thread_id: i64, bytes: u64) {
        if let Some(b) = self.lock().get_mut(&thread_id) {
            *b = bytes;
        }
    }

    /// (thread, history bytes) of each loop running.
    pub fn snapshot(&self) -> Vec<(i64, u64)> {
        self.lock().iter().map(|(t, b)| (*t, *b)).collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<i64, u64>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Removes its loop from `RunningAgents` when dropped (the loop ended, failed or was dropped).
pub(crate) struct RunningGuard(std::sync::Arc<RunningAgents>, i64);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

/// Bytes of the text, images and audio (base64), thinking and tool arguments a message history holds: a cheap stand-in for
/// the memory an agent loop keeps for its conversation.
pub fn history_bytes(messages: &[Message]) -> u64 {
    use ioti_router::Content;
    let content_bytes = |c: &Content| match c {
        Content::Text { text } => text.len(),
        Content::Thinking {
            thinking,
            signature,
            ..
        } => thinking.len() + signature.as_ref().map_or(0, String::len),
        Content::Image { data, .. } | Content::Audio { data, .. } => data.len(),
        Content::ToolCall {
            id,
            name,
            arguments,
        } => id.len() + name.len() + arguments.to_string().len(),
    };
    messages
        .iter()
        .flat_map(|m| match m {
            Message::User { content, .. }
            | Message::Assistant { content, .. }
            | Message::ToolResult { content, .. } => content.iter(),
        })
        .map(|c| content_bytes(c) as u64)
        .sum()
}

/// Records the app process's resident memory and the agent loops running, with their history sizes. Nothing
/// where the resident memory cannot be read.
pub fn record_process_sample(core: &Core) -> anyhow::Result<()> {
    let Some(rss) = ioti_platform::process::resident_memory() else {
        return Ok(());
    };
    let agents = core.state::<RunningAgents>().snapshot();
    core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO process_samples (ts, rss_bytes) VALUES (?1, ?2)",
            rusqlite::params![now_ms(), rss as i64],
        )?;
        let id = tx.last_insert_rowid();
        for (thread_id, bytes) in agents {
            tx.execute(
                "INSERT INTO agent_samples (sample_id, thread_id, history_bytes) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, thread_id, bytes as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// Records a process sample now and every `SAMPLE_INTERVAL` while the Core lives.
pub(crate) fn start_sampling(core: &std::sync::Arc<Core>) {
    let weak = std::sync::Arc::downgrade(core);
    core.spawn(async move {
        let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(core) = weak.upgrade() else { break };
            if let Err(e) = record_process_sample(&core) {
                tracing::warn!("process sample: {e:#}");
            }
        }
    });
}

/// One process sample (`process_samples`) with the agent loops running at it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProcessSample {
    pub ts: i64,
    /// The app process's resident memory in bytes.
    pub rss_bytes: i64,
    pub agents: Vec<AgentSample>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AgentSample {
    pub thread_id: i64,
    /// `requests.thread_kind` of the thread's latest request (bot|channel|task|...); None before its first.
    pub thread_kind: Option<String>,
    /// Bytes of the loop's message history (`history_bytes`).
    pub history_bytes: i64,
}

/// The process samples taken at or after `since` (unix ms), oldest first.
pub fn process_samples(core: &Core, since: i64) -> anyhow::Result<Vec<ProcessSample>> {
    let samples: Vec<(i64, ProcessSample)> = query(
        core,
        "SELECT id, ts, rss_bytes FROM process_samples WHERE ts >= ?1 ORDER BY ts, id",
        vec![Value::Integer(since)],
        |r| {
            Ok((
                r.get(0)?,
                ProcessSample {
                    ts: r.get(1)?,
                    rss_bytes: r.get(2)?,
                    agents: Vec::new(),
                },
            ))
        },
    )?;
    let agents: Vec<(i64, AgentSample)> = query(
        core,
        "SELECT a.sample_id, a.thread_id, a.history_bytes,
                (SELECT q.thread_kind FROM requests q WHERE q.thread_id = a.thread_id ORDER BY q.id DESC LIMIT 1)
         FROM agent_samples a JOIN process_samples p ON p.id = a.sample_id
         WHERE p.ts >= ?1 ORDER BY a.sample_id, a.thread_id",
        vec![Value::Integer(since)],
        |r| {
            Ok((
                r.get(0)?,
                AgentSample {
                    thread_id: r.get(1)?,
                    history_bytes: r.get(2)?,
                    thread_kind: r.get(3)?,
                },
            ))
        },
    )?;
    let mut by_id: BTreeMap<i64, Vec<AgentSample>> = BTreeMap::new();
    for (id, a) in agents {
        by_id.entry(id).or_default().push(a);
    }
    Ok(samples
        .into_iter()
        .map(|(id, mut s)| {
            s.agents = by_id.remove(&id).unwrap_or_default();
            s
        })
        .collect())
}

/// One tool call's time and memory (`tool_calls`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolRun {
    /// When the call ended (unix ms); it started `duration_ms` earlier.
    pub ts: i64,
    pub thread_id: Option<i64>,
    pub tool: String,
    pub duration_ms: i64,
    pub is_error: bool,
    /// Peak resident memory of the processes it started; None: none measured.
    pub peak_rss_bytes: Option<i64>,
}

/// The tool calls that ended at or after `since` (unix ms), oldest first.
pub fn tool_runs(core: &Core, since: i64) -> anyhow::Result<Vec<ToolRun>> {
    query(
        core,
        "SELECT ts, thread_id, tool, duration_ms, is_error, peak_rss_bytes FROM tool_calls
         WHERE ts >= ?1 ORDER BY ts, id",
        vec![Value::Integer(since)],
        |r| {
            Ok(ToolRun {
                ts: r.get(0)?,
                thread_id: r.get(1)?,
                tool: r.get(2)?,
                duration_ms: r.get(3)?,
                is_error: r.get(4)?,
                peak_rss_bytes: r.get(5)?,
            })
        },
    )
}

/// Time and memory of one tool's calls, summed over a period (`tool_summary`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolSummary {
    pub tool: String,
    pub calls: i64,
    pub total_ms: i64,
    pub max_ms: i64,
    /// Calls with a peak resident memory measured.
    pub measured: i64,
    /// Largest and mean peak resident memory of the measured calls; None when none was.
    pub max_peak_rss_bytes: Option<i64>,
    pub avg_peak_rss_bytes: Option<i64>,
}

/// Per tool, the calls that ended at or after `since` (unix ms), longest total time first.
pub fn tool_summary(core: &Core, since: i64) -> anyhow::Result<Vec<ToolSummary>> {
    query(
        core,
        "SELECT tool, COUNT(*), SUM(duration_ms), MAX(duration_ms), COUNT(peak_rss_bytes),
                MAX(peak_rss_bytes), CAST(AVG(peak_rss_bytes) AS INTEGER)
         FROM tool_calls WHERE ts >= ?1 GROUP BY tool ORDER BY SUM(duration_ms) DESC, tool",
        vec![Value::Integer(since)],
        |r| {
            Ok(ToolSummary {
                tool: r.get(0)?,
                calls: r.get(1)?,
                total_ms: r.get(2)?,
                max_ms: r.get(3)?,
                measured: r.get(4)?,
                max_peak_rss_bytes: r.get(5)?,
                avg_peak_rss_bytes: r.get(6)?,
            })
        },
    )
}

/// The bot of `scope` when it is a bot's, for `record_memory_op` (`memory_ops.bot_id` predates the scopes).
pub fn scope_bot(scope: crate::scopes::ScopeRef) -> Option<i64> {
    (scope.kind == crate::scopes::BOT).then_some(scope.id)
}

/// memory_ops row: op add|replace|remove|search_hit|search_miss|compaction. `layer` holds the
/// memory visibility since M10 (older rows have profile|log|note|archive).
pub fn record_memory_op(
    core: &Core,
    bot_id: Option<i64>,
    op: &str,
    layer: Option<&str>,
    n: i64,
) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "INSERT INTO memory_ops (ts, bot_id, op, layer, n) VALUES (?1,?2,?3,?4,?5)",
            rusqlite::params![now_ms(), bot_id, op, layer, n],
        )?;
        Ok(())
    })
}

/// Stores one snapshot per quota window (src-tauri calls this after `ioti_router::quota::fetch_all`)
/// and emits `QuotaChanged` per provider.
pub fn record_quota(
    core: &Core,
    windows: &[ioti_router::quota::QuotaWindow],
) -> anyhow::Result<()> {
    let ts = now_ms();
    core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for w in windows {
            insert_quota(&tx, ts, w)?;
        }
        tx.commit()?;
        Ok(())
    })?;
    emit_quota_changed(core, windows.iter());
    Ok(())
}

/// A header snapshot is kept when the window changed or the last one is older than this
/// (omp ingests headers at most once a minute; a change is what the forecast needs).
const QUOTA_HEADER_INTERVAL_MS: i64 = 5 * 60_000;

/// Stores the subscription windows a model response carried (`RequestMetrics::quota`), skipping
/// windows whose latest snapshot is recent and unchanged. Returns how many were stored.
pub fn record_quota_headers(
    core: &Core,
    windows: &[ioti_router::quota::QuotaWindow],
) -> anyhow::Result<usize> {
    if windows.is_empty() {
        return Ok(0);
    }
    let ts = now_ms();
    let stored: Vec<&ioti_router::quota::QuotaWindow> = core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut stored = Vec::new();
        for w in windows {
            let last: Option<(i64, f64, Option<i64>, bool)> = tx
                .query_row(
                    "SELECT ts, used_fraction, resets_at, limited FROM quota_snapshots
                     WHERE provider = ?1 AND window = ?2 ORDER BY ts DESC LIMIT 1",
                    rusqlite::params![w.provider, w.window],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let unchanged = last.is_some_and(|(t, used, resets, limited)| {
                ts - t < QUOTA_HEADER_INTERVAL_MS
                    && (used - w.used_fraction).abs() < 0.005
                    && limited == w.limited
                    && same_reset(resets, w.resets_at)
            });
            if !unchanged {
                insert_quota(&tx, ts, w)?;
                stored.push(w);
            }
        }
        tx.commit()?;
        Ok(stored)
    })?;
    emit_quota_changed(core, stored.iter().copied());
    Ok(stored.len())
}

fn insert_quota(
    tx: &rusqlite::Transaction,
    ts: i64,
    w: &ioti_router::quota::QuotaWindow,
) -> rusqlite::Result<usize> {
    tx.execute(
        "INSERT INTO quota_snapshots (ts, provider, window, used_fraction, resets_at, limited) VALUES (?1,?2,?3,?4,?5,?6)",
        rusqlite::params![ts, w.provider, w.window, w.used_fraction, w.resets_at, w.limited],
    )
}

fn emit_quota_changed<'a>(
    core: &Core,
    windows: impl Iterator<Item = &'a ioti_router::quota::QuotaWindow>,
) {
    let mut providers: Vec<&str> = windows.map(|w| w.provider.as_str()).collect();
    providers.sort_unstable();
    providers.dedup();
    for provider in providers {
        core.emit(crate::CoreEvent::QuotaChanged {
            provider: provider.to_owned(),
        });
    }
}

/// The usage endpoint and the response headers report the same reset a few seconds apart.
fn same_reset(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= 120_000,
        (a, b) => a == b,
    }
}

/// The rows `sql` with `params` gives, through `map`.
pub fn query<T>(
    core: &Core,
    sql: &str,
    params: Vec<Value>,
    map: impl FnMut(&rusqlite::Row) -> rusqlite::Result<T>,
) -> anyhow::Result<Vec<T>> {
    core.db.with(|c| {
        let mut st = c.prepare(sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(params), map)?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct QuotaStatus {
    pub provider: String,
    pub window: String,
    pub used_fraction: f64,
    pub resets_at: Option<i64>,
    /// Snapshot time.
    pub ts: i64,
    /// Linear burn over the current window, fraction per hour.
    pub burn_per_hour: Option<f64>,
    /// When used_fraction reaches 1.0 at the current burn.
    pub exhausts_at: Option<i64>,
    /// exhausts_at is before resets_at.
    pub exhausts_before_reset: Option<bool>,
    /// The provider refuses requests in this window until resets_at (reported, or 100% used).
    pub limited: bool,
    /// resets_at has passed since the snapshot: the window has reset, used_fraction is no longer current.
    pub stale: bool,
}

/// Snapshots older than this are not read (the longest windows are monthly).
const QUOTA_LOOKBACK_MS: i64 = 35 * 86_400_000;

/// Latest snapshot per provider/window plus a linear burn forecast.
pub fn quota(core: &Core) -> anyhow::Result<Vec<QuotaStatus>> {
    type Row = (String, String, i64, f64, Option<i64>, bool);
    let now = now_ms();
    let rows: Vec<Row> = query(
        core,
        "SELECT provider, window, ts, used_fraction, resets_at, limited FROM quota_snapshots
         WHERE ts >= ?1 ORDER BY provider, window, ts",
        vec![Value::Integer(now - QUOTA_LOOKBACK_MS)],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for chunk in rows.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
        let last = chunk.last().unwrap();
        let points: Vec<(i64, f64)> = chunk
            .iter()
            .filter(|r| same_reset(r.4, last.4))
            .map(|r| (r.2, r.3))
            .collect();
        let mut q = forecast(&last.0, &last.1, &points, last.4);
        q.stale = last.4.is_some_and(|r| r <= now);
        q.limited = !q.stale && (last.5 || q.used_fraction >= 1.0);
        out.push(q);
    }
    Ok(out)
}

/// `points` are (ts, used_fraction) ascending within one reset window; the burn is measured
/// since the last drop (a reset not reflected in resets_at).
fn forecast(
    provider: &str,
    window: &str,
    points: &[(i64, f64)],
    resets_at: Option<i64>,
) -> QuotaStatus {
    let start = points
        .windows(2)
        .rposition(|w| w[1].1 < w[0].1)
        .map_or(0, |i| i + 1);
    let run = &points[start..];
    let (t0, u0) = run[0];
    let (t1, u1) = *run.last().unwrap();
    let rate_per_ms = (t1 > t0 && u1 > u0).then(|| (u1 - u0) / (t1 - t0) as f64);
    let exhausts_at = rate_per_ms.map(|r| t1 + ((1.0 - u1).max(0.0) / r).round() as i64);
    QuotaStatus {
        provider: provider.to_owned(),
        window: window.to_owned(),
        used_fraction: u1,
        resets_at,
        ts: t1,
        burn_per_hour: rate_per_ms.map(|r| r * 3_600_000.0),
        exhausts_at,
        exhausts_before_reset: exhausts_at.zip(resets_at).map(|(e, r)| e < r),
        limited: false,
        stale: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ioti_router::{Cost, ModelCost};

    use super::*;

    /// With core's schema only: the tests of the recording and the quota, core's part of the stats (5.9).
    fn core_only() -> Arc<Core> {
        let dir = std::env::temp_dir().join(format!("harness-stats-{}", std::process::id()));
        Core::open_in_memory(
            dir,
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap()
    }

    fn model() -> Model {
        Model {
            provider: "anthropic".into(),
            id: "claude".into(),
            name: "Claude".into(),
            api: "anthropic-messages".into(),
            base_url: String::new(),
            reasoning: true,
            input: vec!["text".into()],
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
            },
            context_window: 200_000,
            max_tokens: 8192,
            headers: Default::default(),
            kind: None,
        }
    }

    fn assistant(input: u64, output: u64, read: u64, write: u64, stop: StopReason) -> Message {
        let m = model().cost;
        let cost = Cost {
            input: Some(input as f64 * m.input / 1e6),
            output: Some(output as f64 * m.output / 1e6),
            cache_read: Some(read as f64 * m.cache_read / 1e6),
            cache_write: Some(write as f64 * m.cache_write / 1e6),
            total: None,
        };
        let cost = Cost {
            total: Some(
                cost.input.unwrap()
                    + cost.output.unwrap()
                    + cost.cache_read.unwrap()
                    + cost.cache_write.unwrap(),
            ),
            ..cost
        };
        Message::Assistant {
            content: vec![],
            provider: "anthropic".into(),
            model: "claude".into(),
            api: "anthropic-messages".into(),
            usage: Usage {
                input,
                output,
                cache_read: read,
                cache_write: write,
                cost,
            },
            stop_reason: stop,
            error: None,
            timestamp: 0,
        }
    }

    fn record(
        core: &Core,
        thread: Option<i64>,
        msg: &Message,
        metrics: &RequestMetrics,
        h: &BTreeMap<String, String>,
    ) -> i64 {
        let attribution = Attribution {
            thread_kind: "bot".into(),
            scope: Some(crate::scopes::ScopeRef::new(crate::scopes::BOT, 1)),
        };
        let sections = BTreeMap::from([
            ("system".to_string(), 1000u64),
            ("history".to_string(), 9000),
        ]);
        record_request(
            core,
            &RequestRecord {
                thread_id: thread,
                attribution: &attribution,
                model: &model(),
                message: msg,
                metrics,
                sections: &sections,
                prefix_hashes: h,
            },
        )
        .unwrap()
    }

    #[test]
    fn known_zero_and_unknown_costs_are_distinct_in_storage() {
        let core = core_only();
        let mut message = assistant(1, 1, 0, 0, StopReason::Stop);
        if let Message::Assistant { usage, .. } = &mut message {
            usage.cost = Cost {
                total: Some(0.0),
                ..Default::default()
            };
        }
        let id = record(
            &core,
            None,
            &message,
            &RequestMetrics::default(),
            &BTreeMap::new(),
        );
        core.db
            .with(|c| {
                let (known, total): (i64, f64) = c.query_row(
                    "SELECT cost_known, cost_total FROM requests WHERE id = ?",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                assert_eq!(known & 31, 16);
                assert_eq!(total, 0.0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn error_kinds() {
        assert_eq!(error_kind(StopReason::Error, Some(429)), Some("http_429"));
        assert_eq!(error_kind(StopReason::Error, Some(503)), Some("http_5xx"));
        assert_eq!(error_kind(StopReason::Error, Some(401)), Some("auth"));
        assert_eq!(error_kind(StopReason::Error, None), Some("network"));
        assert_eq!(error_kind(StopReason::Error, Some(400)), Some("other"));
        assert_eq!(error_kind(StopReason::Aborted, None), Some("aborted"));
        assert_eq!(error_kind(StopReason::Stop, Some(200)), None);
    }

    #[test]
    fn quota_forecast() {
        let h = 3_600_000;
        // 0.2 -> 0.4 over 2h: 0.1/h, 6h to exhaustion, reset in 4h.
        let q = forecast(
            "anthropic",
            "5h",
            &[(0, 0.2), (h, 0.3), (2 * h, 0.4)],
            Some(6 * h),
        );
        assert!((q.burn_per_hour.unwrap() - 0.1).abs() < 1e-9);
        assert_eq!(q.exhausts_at, Some(8 * h));
        assert_eq!(q.exhausts_before_reset, Some(false));
        // A drop restarts the measurement.
        let q = forecast(
            "anthropic",
            "5h",
            &[(0, 0.9), (h, 0.1), (2 * h, 0.6)],
            Some(3 * h),
        );
        assert!((q.burn_per_hour.unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(q.exhausts_before_reset, Some(true));
        let q = forecast("anthropic", "5h", &[(0, 0.5)], None);
        assert_eq!((q.burn_per_hour, q.exhausts_at), (None, None));

        let core = core_only();
        record_quota(
            &core,
            &[ioti_router::quota::QuotaWindow {
                provider: "codex".into(),
                window: "weekly".into(),
                used_fraction: 0.3,
                resets_at: None,
                limited: false,
            }],
        )
        .unwrap();
        let all = quota(&core).unwrap();
        assert_eq!((all.len(), all[0].used_fraction), (1, 0.3));
    }

    #[test]
    fn antigravity_cli_quota_keeps_model_groups_distinct() {
        let core = core_only();
        let windows = [
            ("gemini-5h", 0.25),
            ("gemini-weekly", 0.5),
            ("3p-5h", 0.0),
            ("3p-weekly", 1.0),
        ]
        .map(|(name, used)| ioti_router::quota::QuotaWindow {
            provider: "antigravity-cli".into(),
            window: name.into(),
            used_fraction: used,
            resets_at: None,
            limited: used >= 1.0,
        });
        record_quota(&core, &windows).unwrap();
        let rows = quota(&core).unwrap();
        assert_eq!(rows.len(), windows.len());
        for expected in windows {
            let actual = rows
                .iter()
                .find(|row| row.window == expected.window)
                .unwrap();
            assert_eq!(actual.provider, expected.provider);
            assert_eq!(actual.used_fraction, expected.used_fraction);
            assert_eq!(actual.limited, expected.limited);
        }
    }

    fn qw(
        window: &str,
        used: f64,
        resets_at: Option<i64>,
        limited: bool,
    ) -> ioti_router::quota::QuotaWindow {
        ioti_router::quota::QuotaWindow {
            provider: "anthropic".into(),
            window: window.into(),
            used_fraction: used,
            resets_at,
            limited,
        }
    }

    #[test]
    fn quota_from_response_headers() {
        let core = core_only();
        let mut rx = core.events.subscribe();
        let reset = now_ms() + 3_600_000;
        // Arrives with a request; the usage poll reported the same reset a second earlier.
        record_quota(&core, &[qw("5h", 0.40, Some(reset - 1_000), false)]).unwrap();
        let msg = assistant(1, 1, 0, 0, StopReason::Stop);
        let metrics = RequestMetrics {
            quota: vec![qw("5h", 0.42, Some(reset), false)],
            ..Default::default()
        };
        record(&core, None, &msg, &metrics, &BTreeMap::new());
        // Unchanged within the interval: not stored again.
        assert_eq!(record_quota_headers(&core, &metrics.quota).unwrap(), 0);
        let count = |core: &Core| -> i64 {
            core.db
                .with(
                    |c| Ok(c.query_row("SELECT COUNT(*) FROM quota_snapshots", [], |r| r.get(0))?),
                )
                .unwrap()
        };
        assert_eq!(count(&core), 2);
        core.db
            .with(|c| {
                Ok(c.execute(
                    "UPDATE quota_snapshots SET ts = ts - 600000 WHERE used_fraction = 0.4",
                    [],
                )?)
            })
            .unwrap();
        let q = &quota(&core).unwrap()[0];
        assert_eq!((q.used_fraction, q.limited, q.stale), (0.42, false, false));
        assert!(q.burn_per_hour.is_some(), "both sources feed one forecast");

        // A rejection is stored at once and reported as limited.
        assert_eq!(
            record_quota_headers(&core, &[qw("5h", 1.0, Some(reset), true)]).unwrap(),
            1
        );
        let q = &quota(&core).unwrap()[0];
        assert!(q.limited);
        let mut changed = 0;
        while let Ok(e) = rx.try_recv() {
            if matches!(e, crate::CoreEvent::QuotaChanged { ref provider } if provider == "anthropic")
            {
                changed += 1;
            }
        }
        assert_eq!(changed, 3, "poll, first header snapshot, rejection");

        // Once the reset passes, the window is stale and no longer limited.
        record_quota(&core, &[qw("weekly", 1.0, Some(now_ms() - 1), true)]).unwrap();
        let w = quota(&core)
            .unwrap()
            .into_iter()
            .find(|q| q.window == "weekly")
            .unwrap();
        assert!(w.stale && !w.limited);
    }
}
