//! OWNER: StatsNotify. Recording (called by agent loop) and dashboard queries. Numbers only.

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
const RATE_LIMIT_DIMENSIONS: &[(&str, &str)] = &[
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
    let rates = r.model.cost;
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
            "INSERT INTO requests (ts, thread_id, epoch, thread_kind, scope_kind, scope_id, provider, model, api,
                stop_reason, error_kind, http_status, retries, duration_ms, ttft_ms,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache,
                context_window, sections, prefix_hashes, cache_break, cache_miss_cost)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30)",
            rusqlite::params![
                ts,
                r.thread_id,
                epoch,
                r.attribution.thread_kind,
                r.attribution.scope.map(|s| s.kind),
                r.attribution.scope.map(|s| s.id),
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
fn cost_no_cache(u: &Usage, input_rate_per_m: f64) -> f64 {
    (u.input + u.cache_read + u.cache_write) as f64 * input_rate_per_m / 1e6 + u.cost.output
}

/// Tokens the previous request left in the cache but this one did not read, priced as the
/// difference between what they cost now (cache write or plain input) and a cache read.
fn cache_miss_cost(u: &Usage, prev_cached: u64, rates: ioti_router::ModelCost) -> f64 {
    let missed = prev_cached
        .saturating_sub(u.cache_read)
        .min(u.input + u.cache_write);
    let rate = if u.cache_write > 0 {
        rates.cache_write
    } else {
        rates.input
    };
    missed as f64 * (rate - rates.cache_read).max(0.0) / 1e6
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
}

pub fn record_tool(core: &Core, r: &ToolRecord) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "INSERT INTO tool_calls (ts, request_id, thread_id, tool, duration_ms, is_error, args_chars, result_chars, truncated)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                now_ms(),
                r.request_id,
                r.thread_id,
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
        let tx = c.transaction()?;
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
        let tx = c.transaction()?;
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

// Dashboard queries

/// The project a request over alias `r` worked for: its scope when that is a project (design-crate-split 5.9).
macro_rules! req_project {
    () => {
        "(CASE WHEN r.scope_kind = 'project' THEN r.scope_id END)"
    };
}
/// The bot a request over alias `r` worked for: its scope when that is a bot, else the bot of its thread (the
/// app's `threads.bot_id`).
macro_rules! req_bot {
    () => {
        "COALESCE(CASE WHEN r.scope_kind = 'bot' THEN r.scope_id END, (SELECT rq_t.bot_id FROM threads rq_t WHERE rq_t.id = r.thread_id))"
    };
}
const REQ_PROJECT: &str = req_project!();
pub(crate) const REQ_BOT: &str = req_bot!();

/// Common dashboard filter. Time range is unix ms, `from` inclusive, `to` exclusive.
/// `model` is a `provider/id` ref.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Filter {
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub project_id: Option<i64>,
    pub bot_id: Option<i64>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub thread_kind: Option<String>,
}

impl Filter {
    /// WHERE body for a requests alias `r` and a time column `ts`.
    pub(crate) fn clause(&self, ts: &str, r: &str) -> (String, Vec<Value>) {
        let mut sql = String::from("1=1");
        let mut params = Vec::new();
        let mut add = |cond: String, v: Value| {
            sql.push_str(" AND ");
            sql.push_str(&cond);
            params.push(v);
        };
        if let Some(v) = self.from {
            add(format!("{ts} >= ?"), v.into());
        }
        if let Some(v) = self.to {
            add(format!("{ts} < ?"), v.into());
        }
        // Over requests (`r.`) the project and the bot come from the scope; the other tables have the columns.
        let (project, bot) = match r {
            "r." => (REQ_PROJECT.to_string(), REQ_BOT.to_string()),
            _ => (format!("{r}project_id"), format!("{r}bot_id")),
        };
        if let Some(v) = self.project_id {
            add(format!("{project} = ?"), v.into());
        }
        if let Some(v) = self.bot_id {
            add(format!("{bot} = ?"), v.into());
        }
        if let Some(v) = &self.model {
            add(
                format!("{r}provider || '/' || {r}model = ?"),
                v.clone().into(),
            );
        }
        if let Some(v) = &self.provider {
            add(format!("{r}provider = ?"), v.clone().into());
        }
        if let Some(v) = &self.thread_kind {
            add(format!("{r}thread_kind = ?"), v.clone().into());
        }
        (sql, params)
    }
}

fn query<T>(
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

/// Escapes `%`, `_` and the backslash for a `LIKE ? ESCAPE` pattern with a backslash escape.
fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn ratio(n: f64, d: f64) -> f64 {
    if d > 0.0 { n / d } else { 0.0 }
}

/// Nearest-rank percentile of an ascending slice.
fn percentile(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    Some(sorted[rank - 1])
}

/// Shared aggregate columns over requests alias `r` (order matches `Totals::from_row`).
const TOTALS_SQL: &str = "COUNT(*), COALESCE(SUM(r.stop_reason = 'error'), 0),
    COALESCE(SUM(r.input_tokens), 0), COALESCE(SUM(r.output_tokens), 0),
    COALESCE(SUM(r.cache_read_tokens), 0), COALESCE(SUM(r.cache_write_tokens), 0),
    COALESCE(SUM(r.cost_total), 0), COALESCE(SUM(r.cost_no_cache), 0),
    AVG(r.ttft_ms), AVG(r.duration_ms),
    COALESCE(SUM(CASE WHEN r.stop_reason != 'error' AND r.duration_ms > COALESCE(r.ttft_ms, 0) THEN r.output_tokens END), 0),
    COALESCE(SUM(CASE WHEN r.stop_reason != 'error' AND r.duration_ms > COALESCE(r.ttft_ms, 0) THEN r.duration_ms - COALESCE(r.ttft_ms, 0) END), 0),
    COALESCE(SUM(r.provider = 'github-copilot'), 0),
    COALESCE(SUM(r.cost_input), 0), COALESCE(SUM(r.cost_output), 0),
    COALESCE(SUM(r.cost_cache_read), 0), COALESCE(SUM(r.cost_cache_write), 0)";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Totals {
    pub requests: i64,
    pub errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cost: f64,
    /// What the same traffic would have cost without any cache hits.
    pub cost_no_cache: f64,
    /// cost_no_cache - cost (net of cache-write premiums).
    pub cache_savings: f64,
    /// cache_read / (input + cache_read + cache_write)
    pub cache_read_rate: f64,
    pub error_rate: f64,
    pub avg_ttft_ms: Option<f64>,
    pub avg_duration_ms: Option<f64>,
    /// Output tokens per second of generation time (duration - ttft), successful requests only.
    pub output_tokens_per_s: f64,
    /// GitHub Copilot premium requests at multiplier 1 (one per model request).
    pub premium_equivalent: i64,
    /// Parts of `cost`: uncached input, output, cache reads, cache writes.
    pub cost_input: f64,
    pub cost_output: f64,
    pub cost_cache_read: f64,
    pub cost_cache_write: f64,
}

impl Totals {
    fn from_row(row: &rusqlite::Row, at: usize) -> rusqlite::Result<Self> {
        let g = |i: usize| row.get::<_, i64>(at + i);
        let (requests, errors, input, output, read, write) =
            (g(0)?, g(1)?, g(2)?, g(3)?, g(4)?, g(5)?);
        let cost: f64 = row.get(at + 6)?;
        let cost_no_cache: f64 = row.get(at + 7)?;
        let gen_out = g(10)?;
        let gen_ms = g(11)?;
        Ok(Self {
            requests,
            errors,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: read,
            cache_write_tokens: write,
            cost,
            cost_no_cache,
            cache_savings: cost_no_cache - cost,
            cache_read_rate: ratio(read as f64, (input + read + write) as f64),
            error_rate: ratio(errors as f64, requests as f64),
            avg_ttft_ms: row.get(at + 8)?,
            avg_duration_ms: row.get(at + 9)?,
            output_tokens_per_s: ratio(gen_out as f64 * 1000.0, gen_ms as f64),
            premium_equivalent: g(12)?,
            cost_input: row.get(at + 13)?,
            cost_output: row.get(at + 14)?,
            cost_cache_read: row.get(at + 15)?,
            cost_cache_write: row.get(at + 16)?,
        })
    }
}

pub fn overview(core: &Core, f: &Filter) -> anyhow::Result<Totals> {
    let (w, p) = f.clause("r.ts", "r.");
    let sql = format!("SELECT {TOTALS_SQL} FROM requests r WHERE {w}");
    Ok(query(core, &sql, p, |row| Totals::from_row(row, 0))?.remove(0))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SeriesPoint {
    /// Bucket start, unix ms (aligned to local time).
    pub ts: i64,
    #[serde(flatten)]
    pub totals: Totals,
}

/// Requests bucketed by `bucket_ms` (e.g. 3_600_000 for hourly), aligned to the local UTC offset.
pub fn time_series(core: &Core, f: &Filter, bucket_ms: i64) -> anyhow::Result<Vec<SeriesPoint>> {
    anyhow::ensure!(bucket_ms > 0, "bucket_ms must be positive");
    let (w, p) = f.clause("r.ts", "r.");
    let sql = format!(
        "SELECT {BUCKET_SQL} AS b, {TOTALS_SQL} FROM requests r WHERE {w} GROUP BY b ORDER BY b"
    );
    query(core, &sql, bucket_params(bucket_ms, p), |row| {
        Ok(SeriesPoint {
            ts: row.get(0)?,
            totals: Totals::from_row(row, 1)?,
        })
    })
}

/// Bucket start of `r.ts`; parameters from `bucket_params`.
const BUCKET_SQL: &str = "((r.ts + ?) / ?) * ? - ?";

/// `BUCKET_SQL` parameters (local UTC offset, bucket) followed by `rest`.
fn bucket_params(bucket_ms: i64, mut rest: Vec<Value>) -> Vec<Value> {
    let offset = chrono::Local::now().offset().local_minus_utc() as i64 * 1000;
    let mut params: Vec<Value> = vec![
        offset.into(),
        bucket_ms.into(),
        bucket_ms.into(),
        offset.into(),
    ];
    params.append(&mut rest);
    params
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BreakdownRow {
    /// Group key: `provider/id`, provider, project id, bot id or thread kind ("" when NULL).
    pub key: String,
    /// Display name for project/bot keys.
    pub label: Option<String>,
    #[serde(flatten)]
    pub totals: Totals,
}

/// Group key and display label of a breakdown dimension over requests alias `r`.
fn dimension(by: &str) -> anyhow::Result<(&'static str, &'static str)> {
    Ok(match by {
        "model" => ("r.provider || '/' || r.model", "NULL"),
        "provider" => ("r.provider", "NULL"),
        "project" => (
            concat!("CAST(", req_project!(), " AS TEXT)"),
            concat!(
                "(SELECT name FROM projects WHERE id = ",
                req_project!(),
                ")"
            ),
        ),
        "bot" => (
            concat!("CAST(", req_bot!(), " AS TEXT)"),
            concat!("(SELECT name FROM bots WHERE id = ", req_bot!(), ")"),
        ),
        "thread_kind" => ("r.thread_kind", "NULL"),
        other => anyhow::bail!("unknown breakdown dimension {other}"),
    })
}

/// `by`: model | provider | project | bot | thread_kind. Sorted by cost, descending.
pub fn breakdown(core: &Core, f: &Filter, by: &str) -> anyhow::Result<Vec<BreakdownRow>> {
    let (key, label) = dimension(by)?;
    let (w, p) = f.clause("r.ts", "r.");
    let sql = format!(
        "SELECT COALESCE({key}, '') AS k, MAX({label}), {TOTALS_SQL} FROM requests r WHERE {w} GROUP BY k ORDER BY SUM(r.cost_total) DESC"
    );
    query(core, &sql, p, |row| {
        Ok(BreakdownRow {
            key: row.get(0)?,
            label: row.get(1)?,
            totals: Totals::from_row(row, 2)?,
        })
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BreakdownPoint {
    /// Bucket start, unix ms (aligned to local time).
    pub ts: i64,
    /// Same key as `BreakdownRow::key`.
    pub key: String,
    #[serde(flatten)]
    pub totals: Totals,
}

/// `breakdown` per `time_series` bucket: how each group's share moves over time.
pub fn breakdown_series(
    core: &Core,
    f: &Filter,
    by: &str,
    bucket_ms: i64,
) -> anyhow::Result<Vec<BreakdownPoint>> {
    anyhow::ensure!(bucket_ms > 0, "bucket_ms must be positive");
    let (key, _) = dimension(by)?;
    let (w, p) = f.clause("r.ts", "r.");
    let sql = format!(
        "SELECT {BUCKET_SQL} AS b, COALESCE({key}, '') AS k, {TOTALS_SQL} FROM requests r WHERE {w}
         GROUP BY b, k ORDER BY b, k"
    );
    query(core, &sql, bucket_params(bucket_ms, p), |row| {
        Ok(BreakdownPoint {
            ts: row.get(0)?,
            key: row.get(1)?,
            totals: Totals::from_row(row, 2)?,
        })
    })
}

/// Which comparison row a request belongs to over requests alias `r` and threads alias `th`: `project`
/// (recorded with a project), `unassigned` (a task thread without one) or `bot` (the bots' own work:
/// conversation, memory passes, compaction of a bot thread, images outside a task, forget).
const PROJECT_GROUP_SQL: &str = concat!(
    "CASE WHEN ",
    req_project!(),
    " IS NOT NULL THEN 'project'
    WHEN r.thread_kind = 'task' OR th.id IN (SELECT thread_id FROM tasks) THEN 'unassigned' ELSE 'bot' END"
);

/// Whether a request ran on a task thread (its turns and compactions).
const TASK_THREAD_SQL: &str = "(r.thread_kind = 'task' OR th.id IN (SELECT thread_id FROM tasks))";

/// One row of the project comparison.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProjectCompareRow {
    /// `project` | `unassigned` | `bot`, as in `PROJECT_GROUP_SQL`.
    pub group: String,
    pub project_id: Option<i64>,
    pub label: Option<String>,
    /// Task threads with a request in the range.
    pub tasks: i64,
    /// Of `tasks`, the ones whose branch was merged.
    pub merged_tasks: i64,
    /// Sum of model response time.
    pub model_ms: i64,
    /// Time the tasks' turns ran: per task thread, the union of its request and tool call spans, so the
    /// idle time between turns (and waits for a limit) is left out. Parallel tasks add up.
    pub work_ms: i64,
    #[serde(flatten)]
    pub totals: Totals,
}

/// Projects side by side: projects by cost, then task threads without a project, then the bots' own work.
/// Compaction on a task thread is recorded with the task's project, so it counts there.
pub fn project_compare(core: &Core, f: &Filter) -> anyhow::Result<Vec<ProjectCompareRow>> {
    let (w, p) = f.clause("r.ts", "r.");
    let sql = format!(
        "SELECT {PROJECT_GROUP_SQL} AS g, {REQ_PROJECT} AS pid, MAX(pr.name),
                COUNT(DISTINCT CASE WHEN {TASK_THREAD_SQL} THEN r.thread_id END), COUNT(DISTINCT tk.id),
                COALESCE(SUM(r.duration_ms), 0), {TOTALS_SQL}
         FROM requests r LEFT JOIN threads th ON th.id = r.thread_id
           LEFT JOIN projects pr ON pr.id = {REQ_PROJECT}
           LEFT JOIN tasks tk ON tk.thread_id = r.thread_id AND tk.merge_state = 'merged'
         WHERE {w} GROUP BY g, pid ORDER BY g = 'bot', g = 'unassigned', SUM(r.cost_total) DESC"
    );
    let mut rows = query(core, &sql, p, |row| {
        Ok(ProjectCompareRow {
            group: row.get(0)?,
            project_id: row.get(1)?,
            label: row.get(2)?,
            tasks: row.get(3)?,
            merged_tasks: row.get(4)?,
            model_ms: row.get(5)?,
            work_ms: 0,
            totals: Totals::from_row(row, 6)?,
        })
    })?;
    // Spans sorted by start per thread: each adds the part past the furthest end so far.
    let (wr, mut pr) = f.clause("r.ts", "r.");
    let (wc, mut pc) = f.clause("c.ts", "r.");
    pr.append(&mut pc);
    let sql = format!(
        "WITH iv AS (
           SELECT r.thread_id AS t, {PROJECT_GROUP_SQL} AS g, {REQ_PROJECT} AS pid, r.ts - r.duration_ms AS s, r.ts AS e
           FROM requests r LEFT JOIN threads th ON th.id = r.thread_id WHERE {wr} AND {TASK_THREAD_SQL}
           UNION ALL
           SELECT r.thread_id, {PROJECT_GROUP_SQL}, {REQ_PROJECT}, c.ts - c.duration_ms, c.ts
           FROM tool_calls c JOIN requests r ON r.id = c.request_id LEFT JOIN threads th ON th.id = r.thread_id
           WHERE {wc} AND {TASK_THREAD_SQL}
         ), m AS (
           SELECT g, pid, s, e, MAX(e) OVER (PARTITION BY t ORDER BY s, e ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS pe
           FROM iv
         )
         SELECT g, pid, SUM(MAX(0, e - MAX(s, COALESCE(pe, s)))) FROM m GROUP BY g, pid"
    );
    let work: Vec<(String, Option<i64>, i64)> =
        query(core, &sql, pr, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    for (g, pid, ms) in work {
        if let Some(row) = rows
            .iter_mut()
            .find(|r| r.group == g && r.project_id == pid)
        {
            row.work_ms = ms;
        }
    }
    Ok(rows)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolStats {
    pub tool: String,
    pub calls: i64,
    pub errors: i64,
    pub error_rate: f64,
    pub p50_ms: Option<i64>,
    pub p95_ms: Option<i64>,
    pub avg_args_chars: f64,
    pub avg_result_chars: f64,
    pub max_result_chars: i64,
    pub truncation_rate: f64,
}

/// Per-tool stats. Attribution filters apply through the originating request.
pub fn tools(core: &Core, f: &Filter) -> anyhow::Result<Vec<ToolStats>> {
    let (w, p) = f.clause("t.ts", "r.");
    let sql = format!(
        "SELECT t.tool, t.duration_ms, t.is_error, t.args_chars, t.result_chars, t.truncated
         FROM tool_calls t LEFT JOIN requests r ON r.id = t.request_id WHERE {w} ORDER BY t.tool, t.duration_ms"
    );
    let rows: Vec<(String, i64, bool, i64, i64, bool)> = query(core, &sql, p, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for chunk in rows.chunk_by(|a, b| a.0 == b.0) {
        let n = chunk.len() as f64;
        let durations: Vec<i64> = chunk.iter().map(|r| r.1).collect();
        let errors = chunk.iter().filter(|r| r.2).count() as i64;
        out.push(ToolStats {
            tool: chunk[0].0.clone(),
            calls: chunk.len() as i64,
            errors,
            error_rate: errors as f64 / n,
            p50_ms: percentile(&durations, 0.5),
            p95_ms: percentile(&durations, 0.95),
            avg_args_chars: chunk.iter().map(|r| r.3 as f64).sum::<f64>() / n,
            avg_result_chars: chunk.iter().map(|r| r.4 as f64).sum::<f64>() / n,
            max_result_chars: chunk.iter().map(|r| r.4).max().unwrap_or(0),
            truncation_rate: chunk.iter().filter(|r| r.5).count() as f64 / n,
        });
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.calls));
    Ok(out)
}

/// Finished sub-agent tasks of one model and effort. `None` = nothing was reported for the group (never 0).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LeaderboardRow {
    /// `provider/id`.
    pub model: String,
    /// `None` = no reasoning request.
    pub effort: Option<String>,
    /// done + failed + cancelled.
    pub tasks: i64,
    pub done: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub success_rate: f64,
    /// Mean of `finished_at - started_at` over tasks that recorded a start.
    pub avg_duration_ms: Option<f64>,
    /// Tasks whose thread has at least one row in `requests`; the averages below are over these.
    pub measured: i64,
    pub avg_requests: Option<f64>,
    /// Prompt tokens per task, cache reads and writes included.
    pub avg_input_tokens: Option<f64>,
    pub avg_output_tokens: Option<f64>,
    pub avg_cost: Option<f64>,
}

/// Outcomes of finished tasks per model and effort, most tasks first. The time range applies to when the task
/// finished; `thread_kind` does not apply. Usage is everything the task's thread ever requested, joined by thread.
// ponytail: deleted tasks drop out (the row is the only place that holds the outcome). Keeping them needs an
// outcome table in stats written at each finish.
pub fn leaderboard(core: &Core, f: &Filter) -> anyhow::Result<Vec<LeaderboardRow>> {
    let mut w = String::from("t.status IN ('done','failed','cancelled')");
    let mut p: Vec<Value> = Vec::new();
    let mut add = |cond: &str, v: Value| {
        w.push_str(" AND ");
        w.push_str(cond);
        p.push(v);
    };
    if let Some(v) = f.from {
        add("COALESCE(t.finished_at, t.updated_at) >= ?", v.into());
    }
    if let Some(v) = f.to {
        add("COALESCE(t.finished_at, t.updated_at) < ?", v.into());
    }
    if let Some(v) = f.project_id {
        add("t.project_id = ?", v.into());
    }
    if let Some(v) = f.bot_id {
        add("t.bot_id = ?", v.into());
    }
    if let Some(v) = &f.model {
        add("t.model = ?", v.clone().into());
    }
    if let Some(v) = &f.provider {
        add(
            "t.model LIKE ? ESCAPE '\\'",
            format!("{}/%", like_escape(v)).into(),
        );
    }
    let sql = format!(
        "WITH u AS (SELECT thread_id, COUNT(*) AS n,
                           SUM(input_tokens + cache_read_tokens + cache_write_tokens) AS i,
                           SUM(output_tokens) AS o, SUM(cost_total) AS c
                    FROM requests WHERE thread_id IS NOT NULL GROUP BY thread_id)
         SELECT t.model, t.effort, COUNT(*), SUM(t.status = 'done'), SUM(t.status = 'failed'),
                SUM(t.status = 'cancelled'),
                AVG(CASE WHEN t.started_at IS NOT NULL AND t.finished_at IS NOT NULL
                         THEN t.finished_at - t.started_at END),
                COUNT(u.thread_id), AVG(u.n), AVG(u.i), AVG(u.o), AVG(u.c)
         FROM tasks t LEFT JOIN u ON u.thread_id = t.thread_id
         WHERE {w} GROUP BY t.model, t.effort ORDER BY COUNT(*) DESC, t.model, t.effort"
    );
    query(core, &sql, p, |r| {
        let tasks: i64 = r.get(2)?;
        let done: i64 = r.get(3)?;
        Ok(LeaderboardRow {
            model: r.get(0)?,
            effort: r.get(1)?,
            tasks,
            done,
            failed: r.get(4)?,
            cancelled: r.get(5)?,
            success_rate: ratio(done as f64, tasks as f64),
            avg_duration_ms: r.get(6)?,
            measured: r.get(7)?,
            avg_requests: r.get(8)?,
            avg_input_tokens: r.get(9)?,
            avg_output_tokens: r.get(10)?,
            avg_cost: r.get(11)?,
        })
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CacheBreakRow {
    pub section: String,
    pub count: i64,
    pub miss_cost: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CacheEpochRow {
    pub bot_id: Option<i64>,
    pub thread_id: Option<i64>,
    pub epoch: Option<i64>,
    pub requests: i64,
    pub cache_read_rate: f64,
    pub miss_cost: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CompactionWarmth {
    pub request_id: i64,
    pub thread_id: i64,
    pub ts: i64,
    /// Time since the previous request on the thread.
    pub gap_ms: Option<i64>,
    /// gap < 5 min: the compaction ran while the prompt cache was still warm.
    pub warm: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CacheDiagnostics {
    pub breaks: Vec<CacheBreakRow>,
    /// $ lost to all misses (breaks and TTL expiry).
    pub miss_cost_total: f64,
    pub by_epoch: Vec<CacheEpochRow>,
    pub compactions: Vec<CompactionWarmth>,
}

pub fn cache_diagnostics(core: &Core, f: &Filter) -> anyhow::Result<CacheDiagnostics> {
    let (w, p) = f.clause("r.ts", "r.");
    let breaks = query(
        core,
        &format!(
            "SELECT r.cache_break, COUNT(*), SUM(r.cache_miss_cost) FROM requests r
             WHERE r.cache_break IS NOT NULL AND {w} GROUP BY r.cache_break ORDER BY COUNT(*) DESC"
        ),
        p.clone(),
        |r| {
            Ok(CacheBreakRow {
                section: r.get(0)?,
                count: r.get(1)?,
                miss_cost: r.get(2)?,
            })
        },
    )?;
    let miss_cost_total = query(
        core,
        &format!("SELECT COALESCE(SUM(r.cache_miss_cost), 0) FROM requests r WHERE {w}"),
        p.clone(),
        |r| r.get(0),
    )?
    .remove(0);
    let by_epoch = query(
        core,
        &format!(
            "SELECT {REQ_BOT}, r.thread_id, r.epoch, COUNT(*), SUM(r.cache_read_tokens),
                    SUM(r.input_tokens + r.cache_read_tokens + r.cache_write_tokens), SUM(r.cache_miss_cost)
             FROM requests r WHERE r.thread_id IS NOT NULL AND {w}
             GROUP BY r.thread_id, r.epoch ORDER BY r.thread_id, r.epoch"
        ),
        p.clone(),
        |r| {
            Ok(CacheEpochRow {
                bot_id: r.get(0)?,
                thread_id: r.get(1)?,
                epoch: r.get(2)?,
                requests: r.get(3)?,
                cache_read_rate: ratio(r.get::<_, i64>(4)? as f64, r.get::<_, i64>(5)? as f64),
                miss_cost: r.get(6)?,
            })
        },
    )?;
    let compactions = query(
        core,
        &format!(
            "SELECT * FROM (SELECT r.id, r.thread_id, r.ts, r.thread_kind,
                    r.ts - LAG(r.ts) OVER (PARTITION BY r.thread_id ORDER BY r.id) AS gap
                FROM requests r WHERE r.thread_id IS NOT NULL AND {w}) WHERE thread_kind = 'compaction' ORDER BY ts"
        ),
        p,
        |r| {
            let gap: Option<i64> = r.get(4)?;
            Ok(CompactionWarmth {
                request_id: r.get(0)?,
                thread_id: r.get(1)?,
                ts: r.get(2)?,
                gap_ms: gap,
                warm: gap.is_some_and(|g| g < 5 * 60_000),
            })
        },
    )?;
    Ok(CacheDiagnostics {
        breaks,
        miss_cost_total,
        by_epoch,
        compactions,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ContextPoint {
    pub request_id: i64,
    pub ts: i64,
    pub epoch: Option<i64>,
    /// Estimated tokens per section.
    pub sections: BTreeMap<String, u64>,
    /// input + cache read + cache write.
    pub prompt_tokens: i64,
    pub context_window: i64,
    pub utilization: f64,
    /// First request of a new compaction epoch.
    pub compacted: bool,
}

/// Context composition of one thread over time (honours `from`/`to`).
pub fn context_composition(
    core: &Core,
    thread_id: i64,
    f: &Filter,
) -> anyhow::Result<Vec<ContextPoint>> {
    let scope = Filter {
        from: f.from,
        to: f.to,
        ..Default::default()
    };
    let (w, mut p) = scope.clause("r.ts", "r.");
    let sql = format!(
        "SELECT r.id, r.ts, r.epoch, r.sections, r.input_tokens + r.cache_read_tokens + r.cache_write_tokens, r.context_window,
                COALESCE(r.epoch != LAG(r.epoch) OVER (ORDER BY r.id), 0)
         FROM requests r WHERE r.thread_id = ? AND {w} ORDER BY r.id"
    );
    let mut params: Vec<Value> = vec![thread_id.into()];
    params.append(&mut p);
    query(core, &sql, params, |r| {
        let sections: String = r.get(3)?;
        let prompt: i64 = r.get(4)?;
        let window: i64 = r.get(5)?;
        Ok(ContextPoint {
            request_id: r.get(0)?,
            ts: r.get(1)?,
            epoch: r.get(2)?,
            sections: serde_json::from_str(&sections).unwrap_or_default(),
            prompt_tokens: prompt,
            context_window: window,
            utilization: ratio(prompt as f64, window as f64),
            compacted: r.get(6)?,
        })
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderHealth {
    pub provider: String,
    pub requests: i64,
    pub http_429: i64,
    pub http_5xx: i64,
    pub auth_errors: i64,
    pub network_errors: i64,
    pub other_errors: i64,
    pub rate_429: f64,
    pub rate_5xx: f64,
    pub retries: i64,
    pub avg_ttft_ms: Option<f64>,
    pub p50_duration_ms: Option<i64>,
    pub p95_duration_ms: Option<i64>,
}

pub fn provider_health(core: &Core, f: &Filter) -> anyhow::Result<Vec<ProviderHealth>> {
    let (w, p) = f.clause("r.ts", "r.");
    let mut out = query(
        core,
        &format!(
            "SELECT r.provider, COUNT(*), COALESCE(SUM(r.error_kind = 'http_429'), 0), COALESCE(SUM(r.error_kind = 'http_5xx'), 0),
                    COALESCE(SUM(r.error_kind = 'auth'), 0), COALESCE(SUM(r.error_kind = 'network'), 0),
                    COALESCE(SUM(r.error_kind = 'other'), 0), COALESCE(SUM(r.retries), 0), AVG(r.ttft_ms)
             FROM requests r WHERE {w} GROUP BY r.provider ORDER BY COUNT(*) DESC"
        ),
        p.clone(),
        |r| {
            let n: i64 = r.get(1)?;
            let h429: i64 = r.get(2)?;
            let h5xx: i64 = r.get(3)?;
            Ok(ProviderHealth {
                provider: r.get(0)?,
                requests: n,
                http_429: h429,
                http_5xx: h5xx,
                auth_errors: r.get(4)?,
                network_errors: r.get(5)?,
                other_errors: r.get(6)?,
                rate_429: ratio(h429 as f64, n as f64),
                rate_5xx: ratio(h5xx as f64, n as f64),
                retries: r.get(7)?,
                avg_ttft_ms: r.get(8)?,
                p50_duration_ms: None,
                p95_duration_ms: None,
            })
        },
    )?;
    let durations: Vec<(String, i64)> = query(
        core,
        &format!(
            "SELECT r.provider, r.duration_ms FROM requests r WHERE {w} ORDER BY r.provider, r.duration_ms"
        ),
        p,
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    for chunk in durations.chunk_by(|a, b| a.0 == b.0) {
        let d: Vec<i64> = chunk.iter().map(|r| r.1).collect();
        if let Some(h) = out.iter_mut().find(|h| h.provider == chunk[0].0) {
            h.p50_duration_ms = percentile(&d, 0.5);
            h.p95_duration_ms = percentile(&d, 0.95);
        }
    }
    Ok(out)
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RateLimitWindow {
    /// requests | tokens | input_tokens | output_tokens
    pub dimension: String,
    pub limit: Option<i64>,
    pub remaining: Option<i64>,
    /// 1 - remaining/limit, clamped to 0..=1; None when limit or remaining is missing or limit is 0.
    pub used_fraction: Option<f64>,
    /// Unix ms.
    pub reset_at: Option<i64>,
    /// Snapshot time (latest of this window's keys).
    pub ts: i64,
    /// reset_at has passed: the window has reset since the snapshot, so used_fraction is no longer current.
    pub stale: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RateLimitStatus {
    pub provider: String,
    pub model: String,
    /// Only dimensions the provider reported, in `RATE_LIMIT_DIMENSIONS` order.
    pub windows: Vec<RateLimitWindow>,
}

/// Latest rate-limit header snapshot per provider/model.
pub fn rate_limits(core: &Core) -> anyhow::Result<Vec<RateLimitStatus>> {
    let rows: Vec<(String, String, String, i64, i64)> = query(
        core,
        "SELECT provider, model, key, ts, value FROM rate_limit_snapshots ORDER BY provider, model",
        Vec::new(),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let now = now_ms();
    let mut out = Vec::new();
    for chunk in rows.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
        let windows = RATE_LIMIT_DIMENSIONS
            .iter()
            .filter_map(|(prefix, dimension)| {
                let get = |suffix: &str| {
                    chunk.iter().find(|r| {
                        r.2.strip_prefix(prefix).and_then(|s| s.strip_prefix('-')) == Some(suffix)
                    })
                };
                let (limit, remaining, reset) = (get("limit"), get("remaining"), get("reset"));
                let ts = [limit, remaining, reset]
                    .into_iter()
                    .flatten()
                    .map(|r| r.3)
                    .max()?;
                let (limit, remaining) = (limit.map(|r| r.4), remaining.map(|r| r.4));
                let reset_at = reset.map(|r| r.4);
                Some(RateLimitWindow {
                    dimension: (*dimension).to_owned(),
                    limit,
                    remaining,
                    used_fraction: limit
                        .zip(remaining)
                        .filter(|(l, _)| *l > 0)
                        .map(|(l, r)| (1.0 - r as f64 / l as f64).clamp(0.0, 1.0)),
                    reset_at,
                    ts,
                    stale: reset_at.is_some_and(|r| r <= now),
                })
            })
            .collect();
        out.push(RateLimitStatus {
            provider: chunk[0].0.clone(),
            model: chunk[0].1.clone(),
            windows,
        });
    }
    Ok(out)
}

/// Subscription quota windows and per-model rate limits, for one usage view.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct UsageLimits {
    pub quota: Vec<QuotaStatus>,
    pub rate_limits: Vec<RateLimitStatus>,
}

pub fn usage_limits(core: &Core) -> anyhow::Result<UsageLimits> {
    Ok(UsageLimits {
        quota: quota(core)?,
        rate_limits: rate_limits(core)?,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BudgetStatus {
    /// daily | monthly
    pub scope: String,
    /// Local midnight / first of month.
    pub period_start: i64,
    pub limit_usd: f64,
    pub spent_usd: f64,
    pub exceeded: bool,
}

/// Budgets from settings `budget_daily_usd` / `budget_monthly_usd` (numbers, local calendar periods).
pub fn budgets(core: &Core) -> anyhow::Result<Vec<BudgetStatus>> {
    use chrono::{Datelike, Local, TimeZone};
    let today = Local::now().date_naive();
    let local_ms = |d: chrono::NaiveDate| {
        Local
            .from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map_or(0, |t| t.timestamp_millis())
    };
    let periods = [
        ("daily", "budget_daily_usd", local_ms(today)),
        (
            "monthly",
            "budget_monthly_usd",
            local_ms(today.with_day(1).unwrap()),
        ),
    ];
    let mut out = Vec::new();
    for (scope, key, start) in periods {
        if let Some(limit) = core.db.setting::<f64>(key)? {
            let spent: f64 = core.db.with(|c| {
                Ok(c.query_row(
                    "SELECT COALESCE(SUM(cost_total), 0) FROM requests WHERE ts >= ?1",
                    [start],
                    |r| r.get(0),
                )?)
            })?;
            out.push(BudgetStatus {
                scope: scope.into(),
                period_start: start,
                limit_usd: limit,
                spent_usd: spent,
                exceeded: spent >= limit,
            });
        }
    }
    Ok(out)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MemoryOpRow {
    pub op: String,
    pub layer: Option<String>,
    pub n: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MemoryStats {
    pub ops: Vec<MemoryOpRow>,
    /// Current memory count per visibility (field name kept from the layer era).
    pub layers: Vec<(String, i64)>,
    /// search_hit / (search_hit + search_miss)
    pub search_hit_rate: f64,
    pub forget_runs: i64,
}

/// Memory ops and counts. Uses `from`/`to` and `bot_id`.
pub fn memory(core: &Core, f: &Filter) -> anyhow::Result<MemoryStats> {
    let scope = Filter {
        from: f.from,
        to: f.to,
        bot_id: f.bot_id,
        ..Default::default()
    };
    let (w, p) = scope.clause("m.ts", "m.");
    let ops = query(
        core,
        &format!(
            "SELECT m.op, m.layer, SUM(m.n) FROM memory_ops m WHERE {w} GROUP BY m.op, m.layer ORDER BY m.op, m.layer"
        ),
        p,
        |r| {
            Ok(MemoryOpRow {
                op: r.get(0)?,
                layer: r.get(1)?,
                n: r.get(2)?,
            })
        },
    )?;
    let bot: Vec<Value> = f.bot_id.map(Value::from).into_iter().collect();
    let bot_cond = if f.bot_id.is_some() {
        "scope_kind = 'bot' AND scope_id = ?"
    } else {
        "1=1"
    };
    let layers = query(
        core,
        &format!(
            "SELECT visibility, COUNT(*) FROM memories WHERE {bot_cond} GROUP BY visibility ORDER BY visibility"
        ),
        bot.clone(),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (wa, pa) = scope.clause("a.ts", "a.");
    let forget_runs = query(
        core,
        &format!("SELECT COUNT(*) FROM forget_audit a WHERE {wa}"),
        pa,
        |r| r.get(0),
    )?
    .remove(0);
    let sum = |op: &str| ops.iter().filter(|o| o.op == op).map(|o| o.n).sum::<i64>() as f64;
    let search_hit_rate = ratio(sum("search_hit"), sum("search_hit") + sum("search_miss"));
    Ok(MemoryStats {
        ops,
        layers,
        search_hit_rate,
        forget_runs,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RequestRow {
    pub id: i64,
    pub ts: i64,
    pub thread_id: Option<i64>,
    pub epoch: Option<i64>,
    pub thread_kind: String,
    pub bot_id: Option<i64>,
    pub project_id: Option<i64>,
    pub provider: String,
    pub model: String,
    pub api: String,
    pub stop_reason: String,
    pub error_kind: Option<String>,
    pub http_status: Option<i64>,
    pub retries: i64,
    pub duration_ms: i64,
    pub ttft_ms: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cost_input: f64,
    pub cost_output: f64,
    pub cost_cache_read: f64,
    pub cost_cache_write: f64,
    pub cost_total: f64,
    pub cost_no_cache: f64,
    pub context_window: i64,
    pub sections: BTreeMap<String, u64>,
    pub prefix_hashes: BTreeMap<String, String>,
    pub cache_break: Option<String>,
    pub cache_miss_cost: f64,
}

const REQUEST_COLS: &str = concat!(
    "r.id, r.ts, r.thread_id, r.epoch, r.thread_kind, ",
    req_bot!(),
    ", ",
    req_project!(),
    ", r.provider, r.model, r.api,
    r.stop_reason, r.error_kind, r.http_status, r.retries, r.duration_ms, r.ttft_ms,
    r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens,
    r.cost_input, r.cost_output, r.cost_cache_read, r.cost_cache_write, r.cost_total, r.cost_no_cache,
    r.context_window, r.sections, r.prefix_hashes, r.cache_break, r.cache_miss_cost"
);

fn request_row(r: &rusqlite::Row) -> rusqlite::Result<RequestRow> {
    let sections: String = r.get(27)?;
    let hashes: String = r.get(28)?;
    Ok(RequestRow {
        id: r.get(0)?,
        ts: r.get(1)?,
        thread_id: r.get(2)?,
        epoch: r.get(3)?,
        thread_kind: r.get(4)?,
        bot_id: r.get(5)?,
        project_id: r.get(6)?,
        provider: r.get(7)?,
        model: r.get(8)?,
        api: r.get(9)?,
        stop_reason: r.get(10)?,
        error_kind: r.get(11)?,
        http_status: r.get(12)?,
        retries: r.get(13)?,
        duration_ms: r.get(14)?,
        ttft_ms: r.get(15)?,
        input_tokens: r.get(16)?,
        output_tokens: r.get(17)?,
        cache_read_tokens: r.get(18)?,
        cache_write_tokens: r.get(19)?,
        cost_input: r.get(20)?,
        cost_output: r.get(21)?,
        cost_cache_read: r.get(22)?,
        cost_cache_write: r.get(23)?,
        cost_total: r.get(24)?,
        cost_no_cache: r.get(25)?,
        context_window: r.get(26)?,
        sections: serde_json::from_str(&sections).unwrap_or_default(),
        prefix_hashes: serde_json::from_str(&hashes).unwrap_or_default(),
        cache_break: r.get(29)?,
        cache_miss_cost: r.get(30)?,
    })
}

/// Newest first.
pub fn requests(
    core: &Core,
    f: &Filter,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Vec<RequestRow>> {
    let (w, mut p) = f.clause("r.ts", "r.");
    p.push(limit.into());
    p.push(offset.into());
    query(
        core,
        &format!(
            "SELECT {REQUEST_COLS} FROM requests r WHERE {w} ORDER BY r.id DESC LIMIT ? OFFSET ?"
        ),
        p,
        request_row,
    )
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolCallRow {
    pub id: i64,
    pub ts: i64,
    pub tool: String,
    pub duration_ms: i64,
    pub is_error: bool,
    pub args_chars: i64,
    pub result_chars: i64,
    pub truncated: bool,
}

/// Request detail drawer: the request and its tool calls.
pub fn request_detail(
    core: &Core,
    id: i64,
) -> anyhow::Result<Option<(RequestRow, Vec<ToolCallRow>)>> {
    let Some(req) = query(
        core,
        &format!("SELECT {REQUEST_COLS} FROM requests r WHERE r.id = ?"),
        vec![id.into()],
        request_row,
    )?
    .pop() else {
        return Ok(None);
    };
    let tools = query(
        core,
        &format!("SELECT {TOOL_COLS} FROM tool_calls t WHERE t.request_id = ? ORDER BY t.id"),
        vec![id.into()],
        tool_call_row,
    )?;
    Ok(Some((req, tools)))
}

const TOOL_COLS: &str =
    "t.id, t.ts, t.tool, t.duration_ms, t.is_error, t.args_chars, t.result_chars, t.truncated";

fn tool_call_row(r: &rusqlite::Row) -> rusqlite::Result<ToolCallRow> {
    Ok(ToolCallRow {
        id: r.get(0)?,
        ts: r.get(1)?,
        tool: r.get(2)?,
        duration_ms: r.get(3)?,
        is_error: r.get(4)?,
        args_chars: r.get(5)?,
        result_chars: r.get(6)?,
        truncated: r.get(7)?,
    })
}

/// CSV of `requests` or `tool_calls` rows matching the filter (all columns, header first).
pub fn export_csv(core: &Core, table: &str, f: &Filter) -> anyhow::Result<String> {
    let sql = match table {
        "requests" => {
            let (w, p) = f.clause("r.ts", "r.");
            (
                format!("SELECT r.* FROM requests r WHERE {w} ORDER BY r.id"),
                p,
            )
        }
        "tool_calls" => {
            let (w, p) = f.clause("t.ts", "r.");
            (
                format!(
                    "SELECT t.* FROM tool_calls t LEFT JOIN requests r ON r.id = t.request_id WHERE {w} ORDER BY t.id"
                ),
                p,
            )
        }
        other => anyhow::bail!("cannot export {other}"),
    };
    core.db.with(|c| {
        let mut st = c.prepare(&sql.0)?;
        let mut out = st
            .column_names()
            .iter()
            .map(|n| csv_field(n))
            .collect::<Vec<_>>()
            .join(",");
        out.push('\n');
        let cols = st.column_count();
        let mut rows = st.query(rusqlite::params_from_iter(sql.1))?;
        while let Some(row) = rows.next()? {
            let fields: Vec<String> = (0..cols)
                .map(|i| match row.get_ref(i) {
                    Ok(rusqlite::types::ValueRef::Integer(v)) => v.to_string(),
                    Ok(rusqlite::types::ValueRef::Real(v)) => v.to_string(),
                    Ok(rusqlite::types::ValueRef::Text(v)) => {
                        csv_field(&String::from_utf8_lossy(v))
                    }
                    _ => String::new(),
                })
                .collect();
            out.push_str(&fields.join(","));
            out.push('\n');
        }
        Ok(out)
    })
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

const OTLP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const OTLP_BATCH: i64 = 500;
/// Serializes the background loop and `export_otlp` calls so a batch is never sent twice.
static OTLP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Last exported row ids, persisted as setting `otlp_cursor`. Tool calls have their own cursor because they are
/// recorded after their request; span ids are derived from row ids, so a late child still links to its parent.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct OtlpCursor {
    pub requests: i64,
    pub tool_calls: i64,
}

/// Exports new rows every 30 s while setting `otlp_endpoint` is set. A failed batch leaves the cursor in place,
/// so the next tick retries it.
pub fn start_otlp(core: std::sync::Arc<Core>) {
    core.clone().spawn(async move {
        let mut tick = tokio::time::interval(OTLP_INTERVAL);
        loop {
            tick.tick().await;
            match core.db.setting::<String>("otlp_endpoint") {
                Ok(Some(url)) if !url.trim().is_empty() => {
                    if let Err(e) = export_otlp(&core).await {
                        tracing::warn!("otlp export: {e:#}");
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("otlp export: {e:#}"),
            }
        }
    });
}

/// POSTs every row past the cursor to `{otlp_endpoint}/v1/traces` (OTLP/HTTP JSON) in batches, advancing the
/// cursor after each accepted batch. Returns the number of spans sent.
pub async fn export_otlp(core: &Core) -> anyhow::Result<usize> {
    let _guard = OTLP_LOCK.lock().await;
    let endpoint = core
        .db
        .setting::<String>("otlp_endpoint")?
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .unwrap_or_default();
    anyhow::ensure!(!endpoint.is_empty(), "otlp_endpoint is not set");
    let url = if endpoint.ends_with("/v1/traces") {
        endpoint
    } else {
        format!("{endpoint}/v1/traces")
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let mut cursor: OtlpCursor = core.db.setting("otlp_cursor")?.unwrap_or_default();
    let mut sent = 0;
    loop {
        let reqs = query(
            core,
            &format!("SELECT {REQUEST_COLS} FROM requests r WHERE r.id > ? ORDER BY r.id LIMIT ?"),
            vec![cursor.requests.into(), OTLP_BATCH.into()],
            request_row,
        )?;
        // Parent request ts (part of the trace id) via join; orphans (request deleted) get None and are skipped.
        let tools = query(
            core,
            &format!(
                "SELECT {TOOL_COLS}, t.request_id, r.ts FROM tool_calls t LEFT JOIN requests r ON r.id = t.request_id WHERE t.id > ? ORDER BY t.id LIMIT ?"
            ),
            vec![cursor.tool_calls.into(), OTLP_BATCH.into()],
            |r| {
                Ok((
                    tool_call_row(r)?,
                    r.get::<_, Option<i64>>(8)?.zip(r.get::<_, Option<i64>>(9)?),
                ))
            },
        )?;
        if reqs.is_empty() && tools.is_empty() {
            return Ok(sent);
        }
        let (payload, spans) = otlp_payload(&reqs, &tools);
        if spans > 0 {
            let resp = client.post(&url).json(&payload).send().await?;
            anyhow::ensure!(
                resp.status().is_success(),
                "collector returned http {}",
                resp.status().as_u16()
            );
            sent += spans;
        }
        cursor.requests = reqs.last().map_or(cursor.requests, |r| r.id);
        cursor.tool_calls = tools.last().map_or(cursor.tool_calls, |t| t.0.id);
        core.db.set_setting("otlp_cursor", &cursor)?;
    }
}

/// Trace per request: `{ts:016x}{id:016x}` (ts keeps ids unique across DB resets). Request span id is the row id;
/// tool span ids set the top bit.
fn otlp_trace_id(request_ts: i64, request_id: i64) -> String {
    format!("{request_ts:016x}{request_id:016x}")
}

fn otlp_span_id(id: i64, tool: bool) -> String {
    format!("{:016x}", id as u64 | if tool { 1 << 63 } else { 0 })
}

fn otlp_nanos(ms: i64) -> String {
    (ms.max(0) as u128 * 1_000_000).to_string()
}

/// OTLP AnyValue from JSON; null drops the attribute. Integers become `intValue` strings (proto3 JSON int64).
fn otlp_any(v: serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::{Value as J, json};
    Some(match v {
        J::Null | J::Object(_) => return None,
        J::Bool(b) => json!({ "boolValue": b }),
        J::Number(n) => match n.as_i64() {
            Some(i) => json!({ "intValue": i.to_string() }),
            None => json!({ "doubleValue": n }),
        },
        J::String(s) => json!({ "stringValue": s }),
        J::Array(a) => {
            json!({ "arrayValue": { "values": a.into_iter().filter_map(otlp_any).collect::<Vec<_>>() } })
        }
    })
}

fn otlp_attrs(pairs: Vec<(&str, serde_json::Value)>) -> Vec<serde_json::Value> {
    pairs
        .into_iter()
        .filter_map(|(k, v)| Some(serde_json::json!({ "key": k, "value": otlp_any(v)? })))
        .collect()
}

/// ExportTraceServiceRequest: one CLIENT span per request (gen_ai semantic conventions; `gen_ai.usage.cost` in USD
/// and `gen_ai.server.time_to_first_token` in seconds are harness extensions) and one INTERNAL child span per tool
/// call. Numbers, ids and names only. Returns (payload, span count).
fn otlp_payload(
    reqs: &[RequestRow],
    tools: &[(ToolCallRow, Option<(i64, i64)>)],
) -> (serde_json::Value, usize) {
    use serde_json::json;
    let status = |error: bool| json!({ "code": if error { 2 } else { 0 } });
    let mut spans: Vec<serde_json::Value> = reqs
        .iter()
        .map(|r| {
            json!({
                "traceId": otlp_trace_id(r.ts, r.id),
                "spanId": otlp_span_id(r.id, false),
                "name": format!("chat {}", r.model),
                "kind": 3,
                "startTimeUnixNano": otlp_nanos(r.ts - r.duration_ms),
                "endTimeUnixNano": otlp_nanos(r.ts),
                "attributes": otlp_attrs(vec![
                    ("gen_ai.operation.name", json!("chat")),
                    ("gen_ai.system", json!(r.provider)),
                    ("gen_ai.provider.name", json!(r.provider)),
                    ("gen_ai.request.model", json!(r.model)),
                    ("gen_ai.response.finish_reasons", json!([r.stop_reason])),
                    ("gen_ai.conversation.id", json!(r.thread_id.map(|t| t.to_string()))),
                    ("gen_ai.usage.input_tokens", json!(r.input_tokens)),
                    ("gen_ai.usage.output_tokens", json!(r.output_tokens)),
                    ("gen_ai.usage.cache_read.input_tokens", json!(r.cache_read_tokens)),
                    ("gen_ai.usage.cache_creation.input_tokens", json!(r.cache_write_tokens)),
                    ("gen_ai.usage.cost", json!(r.cost_total)),
                    ("gen_ai.server.time_to_first_token", json!(r.ttft_ms.map(|t| t as f64 / 1000.0))),
                    ("error.type", json!(r.error_kind)),
                    ("http.response.status_code", json!(r.http_status)),
                    ("harness.api", json!(r.api)),
                    ("harness.thread_kind", json!(r.thread_kind)),
                    ("harness.thread_id", json!(r.thread_id)),
                    ("harness.epoch", json!(r.epoch)),
                    ("harness.bot_id", json!(r.bot_id)),
                    ("harness.project_id", json!(r.project_id)),
                    ("harness.retries", json!(r.retries)),
                    ("harness.context_window", json!(r.context_window)),
                    ("harness.cost_no_cache", json!(r.cost_no_cache)),
                    ("harness.cache_break", json!(r.cache_break)),
                    ("harness.cache_miss_cost", json!(r.cache_miss_cost)),
                ]),
                "status": status(r.error_kind.is_some()),
            })
        })
        .collect();
    spans.extend(tools.iter().filter_map(|(t, parent)| {
        let (request_id, request_ts) = (*parent)?;
        Some(json!({
            "traceId": otlp_trace_id(request_ts, request_id),
            "spanId": otlp_span_id(t.id, true),
            "parentSpanId": otlp_span_id(request_id, false),
            "name": format!("execute_tool {}", t.tool),
            "kind": 1,
            "startTimeUnixNano": otlp_nanos(t.ts - t.duration_ms),
            "endTimeUnixNano": otlp_nanos(t.ts),
            "attributes": otlp_attrs(vec![
                ("gen_ai.operation.name", json!("execute_tool")),
                ("gen_ai.tool.name", json!(t.tool)),
                ("error.type", json!(t.is_error.then_some("tool_error"))),
                ("harness.tool.args_chars", json!(t.args_chars)),
                ("harness.tool.result_chars", json!(t.result_chars)),
                ("harness.tool.truncated", json!(t.truncated)),
            ]),
            "status": status(t.is_error),
        }))
    }));
    let n = spans.len();
    let payload = json!({
        "resourceSpans": [{
            "resource": { "attributes": otlp_attrs(vec![("service.name", json!("ioti"))]) },
            "scopeSpans": [{
                "scope": { "name": "ioti", "version": env!("CARGO_PKG_VERSION") },
                "spans": spans,
            }],
        }],
    });
    (payload, n)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ioti_router::{Cost, ModelCost};

    use super::*;

    fn core() -> Arc<Core> {
        let dir = std::env::temp_dir().join(format!("harness-stats-{}", std::process::id()));
        Core::open_in_memory(
            dir,
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap()
    }

    /// With core's schema only: the tests of the recording and the quota, core's part of the stats (5.9).
    fn core_only() -> Arc<Core> {
        let dir = std::env::temp_dir().join(format!("harness-stats-{}", std::process::id()));
        Core::open_core_only(
            dir,
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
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
            input: input as f64 * m.input / 1e6,
            output: output as f64 * m.output / 1e6,
            cache_read: read as f64 * m.cache_read / 1e6,
            cache_write: write as f64 * m.cache_write / 1e6,
            total: 0.0,
        };
        let cost = Cost {
            total: cost.input + cost.output + cost.cache_read + cost.cache_write,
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

    fn hashes(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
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
            scope: Some(crate::bots::scope(1)),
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
    fn leaderboard_groups_finished_tasks_by_model_and_effort() {
        let core = core();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'anthropic/claude', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES
                       (11, 1, 0), (12, 1, 0), (13, 1, 0), (14, 1, 0), (15, 1, 0);
                     INSERT INTO tasks(id, bot_id, thread_id, title, model, role, effort, status, created_at,
                                       updated_at, started_at, finished_at) VALUES
                       (1, 1, 11, 't', 'anthropic/claude', 'smol', 'high', 'done', 0, 0, 1000, 4000),
                       (2, 1, 12, 't', 'anthropic/claude', 'default', 'high', 'failed', 0, 0, NULL, 5000),
                       (3, 1, 13, 't', 'anthropic/claude', NULL, NULL, 'cancelled', 0, 0, NULL, 6000),
                       (4, 1, 14, 't', 'anthropic/claude', NULL, 'high', 'working', 0, 0, 1000, NULL),
                       (5, 1, 15, 't', 'openai/gpt', NULL, 'low', 'done', 0, 0, 1000, 1100);",
                )?;
                Ok(())
            })
            .unwrap();
        let m = RequestMetrics::default();
        let h = hashes(&[]);
        record(
            &core,
            Some(11),
            &assistant(100, 10, 50, 50, StopReason::Stop),
            &m,
            &h,
        );
        record(
            &core,
            Some(11),
            &assistant(200, 30, 0, 0, StopReason::Stop),
            &m,
            &h,
        );
        // The running task's usage is not counted.
        record(
            &core,
            Some(14),
            &assistant(999, 999, 0, 0, StopReason::Stop),
            &m,
            &h,
        );

        let rows = leaderboard(&core, &Filter::default()).unwrap();
        assert_eq!(rows.len(), 3);
        let high = &rows[0];
        assert_eq!(
            (high.model.as_str(), high.effort.as_deref()),
            ("anthropic/claude", Some("high"))
        );
        assert_eq!(
            (high.tasks, high.done, high.failed, high.cancelled),
            (2, 1, 1, 0)
        );
        assert_eq!(high.success_rate, 0.5);
        assert_eq!(high.avg_duration_ms, Some(3000.0));
        assert_eq!((high.measured, high.avg_requests), (1, Some(2.0)));
        assert_eq!(
            (high.avg_input_tokens, high.avg_output_tokens),
            (Some(400.0), Some(40.0))
        );
        assert!(high.avg_cost.unwrap() > 0.0);
        // Nothing reported stays None, not 0.
        let none = rows.iter().find(|r| r.effort.is_none()).unwrap();
        assert_eq!((none.tasks, none.cancelled, none.success_rate), (1, 1, 0.0));
        assert_eq!((none.avg_duration_ms, none.measured), (None, 0));
        assert!(none.avg_cost.is_none() && none.avg_input_tokens.is_none());

        let f = Filter {
            provider: Some("openai".into()),
            ..Default::default()
        };
        let rows = leaderboard(&core, &f).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model, "openai/gpt");
        let f = Filter {
            from: Some(4500),
            to: Some(5500),
            ..Default::default()
        };
        let rows = leaderboard(&core, &f).unwrap();
        assert_eq!((rows.len(), rows[0].tasks, rows[0].failed), (1, 1, 1));
    }

    #[test]
    fn project_compare_groups_work_and_unions_turn_spans() {
        let core = core();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'anthropic/claude', 0);
                     INSERT INTO projects(id, name, path, default_branch, created_at) VALUES (1, 'alpha', '/a', 'main', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (11, 1, 0), (12, 1, 0), (13, 1, 0); UPDATE bots SET thread_id = 13 WHERE id = 1;
                     INSERT INTO tasks(id, bot_id, thread_id, project_id, title, model, status, merge_state, created_at, updated_at)
                       VALUES (1, 1, 11, 1, 't', 'anthropic/claude', 'done', 'merged', 0, 0),
                              (2, 1, 12, NULL, 't', 'anthropic/claude', 'done', 'none', 0, 0);
                     INSERT INTO requests (id, ts, thread_id, thread_kind, scope_kind, scope_id, provider, model, api, stop_reason,
                       duration_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                       cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window) VALUES
                       (1, 2000, 11, 'task', 'project', 1, 'p', 'm', 'a', 'stop', 1000, 10, 5, 30, 0, 0, 0, 0, 0, 1.0, 1.0, 1),
                       (2, 5000, 11, 'task', 'project', 1, 'p', 'm', 'a', 'stop', 1000, 10, 5, 30, 0, 0, 0, 0, 0, 1.0, 1.0, 1),
                       (3, 100000, 11, 'compaction', 'project', 1, 'p', 'm', 'a', 'stop', 2000, 10, 5, 0, 0, 0, 0, 0, 0, 1.0, 1.0, 1),
                       (4, 2000, 12, 'task', 'bot', 1, 'p', 'm', 'a', 'stop', 500, 1, 1, 0, 0, 0, 0, 0, 0, 0.5, 0.5, 1),
                       (5, 2000, 13, 'bot', 'bot', 1, 'p', 'm', 'a', 'stop', 800, 1, 1, 0, 0, 0, 0, 0, 0, 0.1, 0.1, 1),
                       (6, 2500, NULL, 'memory', 'bot', 1, 'p', 'm', 'a', 'stop', 300, 1, 1, 0, 0, 0, 0, 0, 0, 0.1, 0.1, 1),
                       (7, 3000, 13, 'compaction', 'bot', 1, 'p', 'm', 'a', 'stop', 300, 1, 1, 0, 0, 0, 0, 0, 0, 0.1, 0.1, 1);
                     INSERT INTO tool_calls (ts, request_id, thread_id, tool, duration_ms, is_error, args_chars, result_chars) VALUES
                       (3500, 1, 11, 'bash', 1500, 0, 1, 1),
                       (3000, 1, 11, 'read', 500, 0, 1, 1),
                       (2600, 5, 13, 'bash', 500, 0, 1, 1);",
                )?;
                Ok(())
            })
            .unwrap();
        let rows = project_compare(&core, &Filter::default()).unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.group.as_str(),
                    r.label.as_deref(),
                    r.tasks,
                    r.merged_tasks,
                    r.totals.requests,
                    r.model_ms,
                    r.work_ms,
                )
            })
            .collect();
        // alpha: request spans 1000-2000, 4000-5000 and 98000-100000 plus tools 2000-3500 (2500-3000
        // inside it); the idle time from 5000 to 98000 is not work.
        assert_eq!(
            got,
            [
                ("project", Some("alpha"), 1, 1, 3, 4000, 5500),
                ("unassigned", None, 1, 0, 1, 500, 500),
                ("bot", None, 0, 0, 3, 1400, 0),
            ]
        );
        assert!((rows[0].totals.cache_read_rate - 60.0 / 90.0).abs() < 1e-9);

        let f = Filter {
            to: Some(50_000),
            ..Default::default()
        };
        let rows = project_compare(&core, &f).unwrap();
        assert_eq!((rows[0].totals.requests, rows[0].work_ms), (2, 3500));
    }

    #[test]
    fn cost_no_cache_and_cache_break() {
        let core = core();
        let metrics = RequestMetrics {
            duration_ms: 2000,
            ttft_ms: Some(500),
            ..Default::default()
        };
        let first = record(
            &core,
            Some(9),
            &assistant(100, 50, 0, 10_000, StopReason::Stop),
            &metrics,
            &hashes(&[("tools", "a"), ("system", "b"), ("memory", "c")]),
        );
        let second = record(
            &core,
            Some(9),
            &assistant(100, 50, 10_000, 0, StopReason::ToolUse),
            &metrics,
            &hashes(&[("tools", "a"), ("system", "b"), ("memory", "c")]),
        );
        let third = record(
            &core,
            Some(9),
            &assistant(10_100, 50, 0, 0, StopReason::Stop),
            &metrics,
            &hashes(&[("tools", "a"), ("system", "X"), ("memory", "Y")]),
        );
        let fourth = record(
            &core,
            Some(9),
            &assistant(10, 5, 0, 0, StopReason::Stop),
            &metrics,
            &hashes(&[
                ("tools", "a"),
                ("system", "X"),
                ("memory", "Y"),
                ("zz", "1"),
            ]),
        );
        let rows = requests(&core, &Filter::default(), 10, 0).unwrap();
        let get = |id: i64| rows.iter().find(|r| r.id == id).unwrap().clone();

        // (100 + 10_000) prompt tokens at $3/M + 50 output at $15/M.
        let expect = 10_100.0 * 3.0 / 1e6 + 50.0 * 15.0 / 1e6;
        assert!((get(first).cost_no_cache - expect).abs() < 1e-12);
        assert!((get(second).cost_no_cache - expect).abs() < 1e-12);
        assert!(get(second).cost_total < get(second).cost_no_cache);

        assert_eq!(get(first).cache_break, None);
        assert_eq!(get(second).cache_break, None);
        assert_eq!(get(second).cache_miss_cost, 0.0);
        assert_eq!(get(third).cache_break.as_deref(), Some("system"));
        // 10_000 previously cached tokens billed at the input rate instead of the read rate.
        assert!((get(third).cache_miss_cost - 10_000.0 * (3.0 - 0.3) / 1e6).abs() < 1e-12);
        assert_eq!(get(fourth).cache_break.as_deref(), Some("zz"));

        let other = record(
            &core,
            Some(10),
            &assistant(1, 1, 0, 0, StopReason::Stop),
            &metrics,
            &hashes(&[("system", "Q")]),
        );
        assert_eq!(get_break(&core, other), None);
    }

    fn get_break(core: &Core, id: i64) -> Option<String> {
        request_detail(core, id).unwrap().unwrap().0.cache_break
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
    fn overview_on_seeded_rows() {
        let core = core();
        let ok = RequestMetrics {
            duration_ms: 3000,
            ttft_ms: Some(1000),
            http_status: Some(200),
            ..Default::default()
        };
        let rate_limited = RequestMetrics {
            duration_ms: 100,
            ttft_ms: None,
            http_status: Some(429),
            retries: 2,
            ..Default::default()
        };
        record(
            &core,
            Some(1),
            &assistant(1000, 200, 0, 0, StopReason::Stop),
            &ok,
            &BTreeMap::new(),
        );
        record(
            &core,
            Some(1),
            &assistant(200, 200, 800, 0, StopReason::Stop),
            &ok,
            &BTreeMap::new(),
        );
        record(
            &core,
            Some(1),
            &assistant(0, 0, 0, 0, StopReason::Error),
            &rate_limited,
            &BTreeMap::new(),
        );
        record_tool(
            &core,
            &ToolRecord {
                request_id: Some(1),
                thread_id: 1,
                tool: "read",
                duration_ms: 10,
                is_error: false,
                args_chars: 20,
                result_chars: 1000,
                truncated: false,
            },
        )
        .unwrap();
        record_tool(
            &core,
            &ToolRecord {
                request_id: Some(1),
                thread_id: 1,
                tool: "read",
                duration_ms: 30,
                is_error: true,
                args_chars: 20,
                result_chars: 50,
                truncated: true,
            },
        )
        .unwrap();

        let o = overview(&core, &Filter::default()).unwrap();
        assert_eq!(
            (
                o.requests,
                o.errors,
                o.input_tokens,
                o.output_tokens,
                o.cache_read_tokens
            ),
            (3, 1, 1200, 400, 800)
        );
        assert!((o.error_rate - 1.0 / 3.0).abs() < 1e-9);
        assert!((o.cache_read_rate - 800.0 / 2000.0).abs() < 1e-9);
        assert!((o.cache_savings - 800.0 * (3.0 - 0.3) / 1e6).abs() < 1e-9);
        // 400 output tokens over 2 x 2s of generation.
        assert!((o.output_tokens_per_s - 100.0).abs() < 1e-9);
        assert_eq!(o.avg_ttft_ms, Some(1000.0));

        let none = overview(
            &core,
            &Filter {
                provider: Some("openai".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(none.requests, 0);
        let m = overview(
            &core,
            &Filter {
                model: Some("anthropic/claude".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(m.requests, 3);

        let by_model = breakdown(&core, &Filter::default(), "model").unwrap();
        assert_eq!(by_model.len(), 1);
        assert_eq!(by_model[0].key, "anthropic/claude");
        assert_eq!(
            time_series(&core, &Filter::default(), 86_400_000)
                .unwrap()
                .iter()
                .map(|p| p.totals.requests)
                .sum::<i64>(),
            3
        );
        let by_model_t = breakdown_series(&core, &Filter::default(), "model", 86_400_000).unwrap();
        assert!(by_model_t.iter().all(|p| p.key == "anthropic/claude"));
        assert_eq!(by_model_t.iter().map(|p| p.totals.requests).sum::<i64>(), 3);
        assert!(breakdown_series(&core, &Filter::default(), "nope", 86_400_000).is_err());
        let parts = o.cost_input + o.cost_output + o.cost_cache_read + o.cost_cache_write;
        assert!((parts - o.cost).abs() < 1e-9);

        let health = provider_health(&core, &Filter::default()).unwrap();
        assert_eq!(
            (
                health[0].http_429,
                health[0].retries,
                health[0].p50_duration_ms
            ),
            (1, 2, Some(3000))
        );

        let t = tools(&core, &Filter::default()).unwrap();
        assert_eq!(
            (t[0].calls, t[0].errors, t[0].p50_ms, t[0].p95_ms),
            (2, 1, Some(10), Some(30))
        );
        assert_eq!(t[0].truncation_rate, 0.5);

        let csv = export_csv(&core, "requests", &Filter::default()).unwrap();
        assert_eq!(csv.lines().count(), 4);
        assert!(csv.starts_with("id,ts,thread_id,epoch,"));
        assert_eq!(
            export_csv(&core, "tool_calls", &Filter::default())
                .unwrap()
                .lines()
                .count(),
            3
        );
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

    #[test]
    fn rate_limit_snapshots() {
        let core = core_only();
        let metrics = |pairs: &[(&str, &str)]| RequestMetrics {
            rate_limit: hashes(pairs),
            ..Default::default()
        };
        let future = (now_ms() + 3_600_000).to_string();
        let msg = assistant(1, 1, 0, 0, StopReason::Stop);
        record(
            &core,
            None,
            &msg,
            &metrics(&[
                ("requests-limit", "100"),
                ("requests-remaining", "75"),
                ("requests-reset", &future),
                // No limit: used_fraction unknown. Reset in the past: stale.
                ("tokens-remaining", "10"),
                ("tokens-reset", "1"),
                ("output-tokens-limit", "0"),
                ("output-tokens-remaining", "0"),
                // Outside the key contract or not a number: dropped.
                ("retry-after", "5"),
                ("input-tokens-limit", "abc"),
            ]),
            &BTreeMap::new(),
        );
        record(
            &core,
            None,
            &msg,
            &metrics(&[("requests-remaining", "40")]),
            &BTreeMap::new(),
        );
        record(&core, None, &msg, &metrics(&[]), &BTreeMap::new());

        let rows: i64 = core
            .db
            .with(|c| {
                Ok(
                    c.query_row("SELECT COUNT(*) FROM rate_limit_snapshots", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(rows, 7);

        let all = usage_limits(&core).unwrap().rate_limits;
        assert_eq!(all.len(), 1);
        assert_eq!(
            (all[0].provider.as_str(), all[0].model.as_str()),
            ("anthropic", "claude")
        );
        let w = &all[0].windows;
        let dims: Vec<_> = w.iter().map(|w| w.dimension.as_str()).collect();
        assert_eq!(dims, ["requests", "tokens", "output_tokens"]);

        // Upsert kept the latest remaining; untouched keys stay.
        assert_eq!((w[0].limit, w[0].remaining), (Some(100), Some(40)));
        assert!((w[0].used_fraction.unwrap() - 0.6).abs() < 1e-9);
        assert_eq!(w[0].reset_at, future.parse().ok());
        assert!(!w[0].stale);

        assert_eq!((w[1].limit, w[1].used_fraction), (None, None));
        assert!(w[1].stale);

        assert_eq!(
            (w[2].limit, w[2].used_fraction, w[2].stale),
            (Some(0), None, false)
        );
    }

    #[test]
    fn budgets_and_memory() {
        let core = core();
        core.db.set_setting("budget_monthly_usd", &5.0).unwrap();
        let m = assistant(1_000_000, 0, 0, 0, StopReason::Stop);
        record(
            &core,
            None,
            &m,
            &RequestMetrics::default(),
            &BTreeMap::new(),
        );
        let b = budgets(&core).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(
            (b[0].scope.as_str(), b[0].spent_usd, b[0].exceeded),
            ("monthly", 3.0, false)
        );

        record_memory_op(&core, Some(1), "search_hit", Some("log"), 3).unwrap();
        record_memory_op(&core, Some(1), "search_miss", None, 1).unwrap();
        let s = memory(
            &core,
            &Filter {
                bot_id: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.ops.len(), 2);
        assert_eq!(s.search_hit_rate, 0.75);
    }

    /// Answers each connection with the next scripted status; returns the base URL and the (path, JSON body) pairs.
    async fn mock_collector(
        statuses: Vec<u16>,
    ) -> (
        String,
        tokio::task::JoinHandle<Vec<(String, serde_json::Value)>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut got = Vec::new();
            for status in statuses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
                let header_end = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                let path = head.split_whitespace().nth(1).unwrap().to_owned();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                while buf.len() < header_end + len {
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                got.push((
                    path,
                    serde_json::from_slice(&buf[header_end..header_end + len]).unwrap(),
                ));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.shutdown().await.ok();
            }
            got
        });
        (url, handle)
    }

    fn attr<'a>(span: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
        &span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == key)
            .unwrap_or_else(|| panic!("no {key}"))["value"]
    }

    #[tokio::test]
    async fn otlp_export_to_mock_collector() {
        let core = core();
        assert!(export_otlp(&core).await.is_err(), "no endpoint set");
        let ok = RequestMetrics {
            duration_ms: 2000,
            ttft_ms: Some(500),
            http_status: Some(200),
            ..Default::default()
        };
        let failed = RequestMetrics {
            duration_ms: 100,
            http_status: Some(429),
            ..Default::default()
        };
        let first = record(
            &core,
            Some(7),
            &assistant(100, 50, 30, 20, StopReason::ToolUse),
            &ok,
            &BTreeMap::new(),
        );
        let second = record(
            &core,
            Some(7),
            &assistant(0, 0, 0, 0, StopReason::Error),
            &failed,
            &BTreeMap::new(),
        );
        for (tool, is_error) in [("read", false), ("bash", true)] {
            let rec = ToolRecord {
                request_id: Some(first),
                thread_id: 7,
                tool,
                duration_ms: 40,
                is_error,
                args_chars: 10,
                result_chars: 99,
                truncated: false,
            };
            record_tool(&core, &rec).unwrap();
        }

        let (url, collector) = mock_collector(vec![500, 200]).await;
        core.db
            .set_setting("otlp_endpoint", &format!("{url}/"))
            .unwrap();
        assert!(export_otlp(&core).await.is_err());
        assert_eq!(
            core.db.setting::<OtlpCursor>("otlp_cursor").unwrap(),
            None,
            "failure must not advance the cursor"
        );
        assert_eq!(export_otlp(&core).await.unwrap(), 4);
        assert_eq!(
            core.db.setting::<OtlpCursor>("otlp_cursor").unwrap(),
            Some(OtlpCursor {
                requests: second,
                tool_calls: 2
            })
        );
        let got = collector.await.unwrap();
        assert_eq!(got[0], got[1], "the failed batch is retried unchanged");
        let (path, body) = &got[1];
        assert_eq!(path, "/v1/traces");

        let rs = &body["resourceSpans"][0];
        assert_eq!(attr(&rs["resource"], "service.name")["stringValue"], "ioti");
        let spans = rs["scopeSpans"][0]["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 4);
        let (req, err, tools) = (&spans[0], &spans[1], &spans[2..]);
        assert_eq!(
            (req["name"].as_str(), req["kind"].as_i64()),
            (Some("chat claude"), Some(3))
        );
        assert_eq!(
            attr(req, "gen_ai.provider.name")["stringValue"],
            "anthropic"
        );
        assert_eq!(attr(req, "gen_ai.request.model")["stringValue"], "claude");
        assert_eq!(attr(req, "gen_ai.usage.input_tokens")["intValue"], "100");
        assert_eq!(attr(req, "gen_ai.usage.output_tokens")["intValue"], "50");
        assert_eq!(
            attr(req, "gen_ai.usage.cache_read.input_tokens")["intValue"],
            "30"
        );
        assert_eq!(
            attr(req, "gen_ai.usage.cache_creation.input_tokens")["intValue"],
            "20"
        );
        assert_eq!(
            attr(req, "gen_ai.server.time_to_first_token")["doubleValue"],
            0.5
        );
        assert!(
            attr(req, "gen_ai.usage.cost")["doubleValue"]
                .as_f64()
                .unwrap()
                > 0.0
        );
        assert_eq!(
            attr(req, "gen_ai.response.finish_reasons")["arrayValue"]["values"][0]["stringValue"],
            "tool_use"
        );
        assert_eq!(req["status"]["code"], 0);
        let end: u128 = req["endTimeUnixNano"].as_str().unwrap().parse().unwrap();
        let start: u128 = req["startTimeUnixNano"].as_str().unwrap().parse().unwrap();
        assert_eq!(end - start, 2_000_000_000);
        assert_eq!(attr(err, "error.type")["stringValue"], "http_429");
        assert_eq!(err["status"]["code"], 2);
        assert_ne!(err["traceId"], req["traceId"]);
        for t in tools {
            assert_eq!(t["traceId"], req["traceId"]);
            assert_eq!(t["parentSpanId"], req["spanId"]);
            assert_ne!(t["spanId"], req["spanId"]);
            assert_eq!(t["traceId"].as_str().unwrap().len(), 32);
            assert_eq!(t["spanId"].as_str().unwrap().len(), 16);
        }
        assert_eq!(attr(&tools[1], "gen_ai.tool.name")["stringValue"], "bash");
        assert_eq!(
            (
                attr(&tools[1], "error.type")["stringValue"].as_str(),
                tools[1]["status"]["code"].as_i64()
            ),
            (Some("tool_error"), Some(2))
        );

        // Nothing new: no request is made (the mock is gone, so a POST would fail).
        assert_eq!(export_otlp(&core).await.unwrap(), 0);
        // A late tool call is exported alone and still links to its request.
        let (url, collector) = mock_collector(vec![200]).await;
        core.db.set_setting("otlp_endpoint", &url).unwrap();
        let rec = ToolRecord {
            request_id: Some(first),
            thread_id: 7,
            tool: "grep",
            duration_ms: 1,
            is_error: false,
            args_chars: 1,
            result_chars: 1,
            truncated: false,
        };
        record_tool(&core, &rec).unwrap();
        assert_eq!(export_otlp(&core).await.unwrap(), 1);
        let got = collector.await.unwrap();
        assert_eq!(
            got[0].1["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["parentSpanId"],
            req["spanId"]
        );
        assert_eq!(
            core.db.setting::<OtlpCursor>("otlp_cursor").unwrap(),
            Some(OtlpCursor {
                requests: second,
                tool_calls: 3
            })
        );
    }
}

/// `cargo test --workspace --release stats::bench -- --ignored --nocapture`
#[cfg(test)]
mod bench {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    #[test]
    #[ignore]
    fn queries_on_1m_requests() {
        let dir = std::env::temp_dir().join("harness-stats-bench");
        let core = Core::open_in_memory(
            dir,
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap();
        core.db
            .with(|c| {
                c.execute_batch(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000000)
                     INSERT INTO requests (ts, thread_id, epoch, thread_kind, scope_kind, scope_id, provider, model, api, stop_reason,
                       duration_ms, ttft_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                       cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window, cache_break, cache_miss_cost)
                     SELECT i * 2600, i % 500, i % 7, CASE i % 3 WHEN 0 THEN 'bot' ELSE 'worker' END, 'project', i % 20,
                       'p' || (i % 5), 'm' || (i % 12), 'a', CASE WHEN i % 50 = 0 THEN 'error' ELSE 'stop' END,
                       1000 + i % 5000, 300 + i % 700, 500, 200, 20000, 1000, 0.001, 0.003, 0.0006, 0.0037, 0.0083, 0.07, 200000,
                       CASE WHEN i % 100 = 0 THEN 'system' END, 0.0
                     FROM n;",
                )?;
                Ok(())
            })
            .unwrap();
        let all = Filter::default();
        let month = Filter {
            from: Some(2_600_000_000 - 30 * 86_400_000),
            project_id: Some(3),
            ..Default::default()
        };
        for (name, f) in [("all", &all), ("30d+project", &month)] {
            let t = Instant::now();
            overview(&core, f).unwrap();
            let o = t.elapsed();
            let t = Instant::now();
            time_series(&core, f, 86_400_000).unwrap();
            let s = t.elapsed();
            let t = Instant::now();
            breakdown(&core, f, "model").unwrap();
            let b = t.elapsed();
            let t = Instant::now();
            cache_diagnostics(&core, f).unwrap();
            let c = t.elapsed();
            let t = Instant::now();
            project_compare(&core, f).unwrap();
            let pc = t.elapsed();
            println!(
                "{name}: overview {o:?}, daily series {s:?}, by model {b:?}, cache diagnostics {c:?}, projects {pc:?}"
            );
        }
    }
}
