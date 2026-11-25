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

/// Stores one snapshot per quota window (src-tauri calls this after `router::quota::fetch_all`).
pub fn record_quota(core: &Core, windows: &[router::quota::QuotaWindow]) -> anyhow::Result<()> {
    let ts = now_ms();
    core.db.with(|c| {
        let tx = c.transaction()?;
        for w in windows {
            tx.execute(
                "INSERT INTO quota_snapshots (ts, provider, window, used_fraction, resets_at) VALUES (?1,?2,?3,?4,?5)",
                rusqlite::params![ts, w.provider, w.window, w.used_fraction, w.resets_at],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

// Dashboard queries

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
    fn clause(&self, ts: &str, r: &str) -> (String, Vec<Value>) {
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
        if let Some(v) = self.project_id {
            add(format!("{r}project_id = ?"), v.into());
        }
        if let Some(v) = self.bot_id {
            add(format!("{r}bot_id = ?"), v.into());
        }
        if let Some(v) = &self.model {
            add(format!("{r}provider || '/' || {r}model = ?"), v.clone().into());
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
    COALESCE(SUM(r.provider = 'github-copilot'), 0)";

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
}

impl Totals {
    fn from_row(row: &rusqlite::Row, at: usize) -> rusqlite::Result<Self> {
        let g = |i: usize| row.get::<_, i64>(at + i);
        let (requests, errors, input, output, read, write) = (g(0)?, g(1)?, g(2)?, g(3)?, g(4)?, g(5)?);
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
    let offset = chrono::Local::now().offset().local_minus_utc() as i64 * 1000;
    let (w, mut p) = f.clause("r.ts", "r.");
    let sql = format!(
        "SELECT ((r.ts + ?) / ?) * ? - ? AS b, {TOTALS_SQL} FROM requests r WHERE {w} GROUP BY b ORDER BY b"
    );
    let mut params: Vec<Value> = vec![offset.into(), bucket_ms.into(), bucket_ms.into(), offset.into()];
    params.append(&mut p);
    query(core, &sql, params, |row| Ok(SeriesPoint { ts: row.get(0)?, totals: Totals::from_row(row, 1)? }))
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

/// `by`: model | provider | project | bot | thread_kind. Sorted by cost, descending.
pub fn breakdown(core: &Core, f: &Filter, by: &str) -> anyhow::Result<Vec<BreakdownRow>> {
    let (key, label) = match by {
        "model" => ("r.provider || '/' || r.model", "NULL"),
        "provider" => ("r.provider", "NULL"),
        "project" => ("CAST(r.project_id AS TEXT)", "(SELECT name FROM projects WHERE id = r.project_id)"),
        "bot" => ("CAST(r.bot_id AS TEXT)", "(SELECT name FROM bots WHERE id = r.bot_id)"),
        "thread_kind" => ("r.thread_kind", "NULL"),
        other => anyhow::bail!("unknown breakdown dimension {other}"),
    };
    let (w, p) = f.clause("r.ts", "r.");
    let sql = format!(
        "SELECT COALESCE({key}, '') AS k, MAX({label}), {TOTALS_SQL} FROM requests r WHERE {w} GROUP BY k ORDER BY SUM(r.cost_total) DESC"
    );
    query(core, &sql, p, |row| Ok(BreakdownRow { key: row.get(0)?, label: row.get(1)?, totals: Totals::from_row(row, 2)? }))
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
    let rows: Vec<(String, i64, bool, i64, i64, bool)> =
        query(core, &sql, p, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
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

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct IssueStats {
    /// Issues that reached done or failed in range.
    pub finished: i64,
    pub done: i64,
    pub failed: i64,
    pub success_rate: f64,
    /// created -> done, done issues only.
    pub avg_time_to_done_ms: Option<f64>,
    /// Average request cost over finished issues.
    pub cost_per_issue: f64,
    /// Total cost of finished issues (failed included) divided by done ones.
    pub cost_per_merged_issue: Option<f64>,
    pub avg_attempts: Option<f64>,
    /// Transitions into needs_input in range (human interventions).
    pub needs_input: i64,
    /// review -> anything but done.
    pub review_rejections: i64,
}

/// Issue outcomes. Uses `from`/`to` (on finished_at / transition ts) and `project_id` only.
pub fn issues(core: &Core, f: &Filter) -> anyhow::Result<IssueStats> {
    let scope = Filter { from: f.from, to: f.to, project_id: f.project_id, ..Default::default() };
    let (wi, pi) = scope.clause("i.finished_at", "i.");
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(i.state = 'done'), 0), COALESCE(SUM(i.state = 'failed'), 0),
                AVG(CASE WHEN i.state = 'done' THEN i.finished_at - i.created_at END),
                COALESCE(AVG(COALESCE(c.cost, 0)), 0), COALESCE(SUM(COALESCE(c.cost, 0)), 0), AVG(i.attempts)
         FROM issues i LEFT JOIN (SELECT issue_id, SUM(cost_total) AS cost FROM requests WHERE issue_id IS NOT NULL GROUP BY issue_id) c
           ON c.issue_id = i.id
         WHERE i.state IN ('done', 'failed') AND {wi}"
    );
    let mut s = query(core, &sql, pi, |r| {
        let done: i64 = r.get(1)?;
        let total_cost: f64 = r.get(5)?;
        Ok(IssueStats {
            finished: r.get(0)?,
            done,
            failed: r.get(2)?,
            avg_time_to_done_ms: r.get(3)?,
            cost_per_issue: r.get(4)?,
            cost_per_merged_issue: (done > 0).then(|| total_cost / done as f64),
            avg_attempts: r.get(6)?,
            ..Default::default()
        })
    })?
    .remove(0);
    s.success_rate = ratio(s.done as f64, s.finished as f64);
    let (wt, pt) = scope.clause("t.ts", "t.");
    let sql = format!(
        "SELECT COALESCE(SUM(t.to_state = 'needs_input'), 0),
                COALESCE(SUM(t.from_state = 'review' AND t.to_state NOT IN ('done', 'review')), 0)
         FROM issue_transitions t WHERE {wt}"
    );
    (s.needs_input, s.review_rejections) = query(core, &sql, pt, |r| Ok((r.get(0)?, r.get(1)?)))?.remove(0);
    Ok(s)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LeaderboardRow {
    /// Issue label, or "*" for all issues.
    pub label: String,
    /// `provider/id` that spent the most on the issue.
    pub model: String,
    pub issues: i64,
    pub done: i64,
    pub success_rate: f64,
    pub avg_cost: f64,
    /// started -> finished, done issues only.
    pub avg_duration_ms: Option<f64>,
}

/// Model leaderboard on finished issues, per label. Uses `from`/`to` (finished_at) and `project_id`.
pub fn leaderboard(core: &Core, f: &Filter) -> anyhow::Result<Vec<LeaderboardRow>> {
    let scope = Filter { from: f.from, to: f.to, project_id: f.project_id, ..Default::default() };
    let (w, p) = scope.clause("i.finished_at", "i.");
    // SQLite returns the bare column `m` from the row holding MAX(c).
    let sql = format!(
        "WITH im AS (SELECT issue_id, provider || '/' || model AS m, SUM(cost_total) AS c
                     FROM requests WHERE issue_id IS NOT NULL GROUP BY issue_id, m),
              best AS (SELECT issue_id, m, MAX(c) FROM im GROUP BY issue_id),
              cost AS (SELECT issue_id, SUM(c) AS c FROM im GROUP BY issue_id),
              fin AS (SELECT i.id, i.labels, i.state, i.finished_at - COALESCE(i.started_at, i.created_at) AS dur
                      FROM issues i WHERE i.state IN ('done', 'failed') AND {w}),
              lab AS (SELECT '*' AS label, id FROM fin
                      UNION ALL SELECT j.value, fin.id FROM fin, json_each(fin.labels) j)
         SELECT lab.label, best.m, COUNT(*), SUM(fin.state = 'done'), AVG(cost.c),
                AVG(CASE WHEN fin.state = 'done' THEN fin.dur END)
         FROM lab JOIN fin ON fin.id = lab.id JOIN best ON best.issue_id = fin.id JOIN cost ON cost.issue_id = fin.id
         GROUP BY lab.label, best.m ORDER BY lab.label, SUM(fin.state = 'done') * 1.0 / COUNT(*) DESC, AVG(cost.c)"
    );
    query(core, &sql, p, |r| {
        let issues: i64 = r.get(2)?;
        let done: i64 = r.get(3)?;
        Ok(LeaderboardRow {
            label: r.get(0)?,
            model: r.get(1)?,
            issues,
            done,
            success_rate: ratio(done as f64, issues as f64),
            avg_cost: r.get(4)?,
            avg_duration_ms: r.get(5)?,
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
        |r| Ok(CacheBreakRow { section: r.get(0)?, count: r.get(1)?, miss_cost: r.get(2)? }),
    )?;
    let miss_cost_total =
        query(core, &format!("SELECT COALESCE(SUM(r.cache_miss_cost), 0) FROM requests r WHERE {w}"), p.clone(), |r| r.get(0))?
            .remove(0);
    let by_epoch = query(
        core,
        &format!(
            "SELECT r.bot_id, r.thread_id, r.epoch, COUNT(*), SUM(r.cache_read_tokens),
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
    Ok(CacheDiagnostics { breaks, miss_cost_total, by_epoch, compactions })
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
pub fn context_composition(core: &Core, thread_id: i64, f: &Filter) -> anyhow::Result<Vec<ContextPoint>> {
    let scope = Filter { from: f.from, to: f.to, ..Default::default() };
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
        &format!("SELECT r.provider, r.duration_ms FROM requests r WHERE {w} ORDER BY r.provider, r.duration_ms"),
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
}

/// Latest snapshot per provider/window plus a linear burn forecast.
pub fn quota(core: &Core) -> anyhow::Result<Vec<QuotaStatus>> {
    let rows: Vec<(String, String, i64, f64, Option<i64>)> = query(
        core,
        "SELECT provider, window, ts, used_fraction, resets_at FROM quota_snapshots ORDER BY provider, window, ts",
        Vec::new(),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let mut out = Vec::new();
    for chunk in rows.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
        let last = chunk.last().unwrap();
        let points: Vec<(i64, f64)> = chunk.iter().filter(|r| r.4 == last.4).map(|r| (r.2, r.3)).collect();
        out.push(forecast(&last.0, &last.1, &points, last.4));
    }
    Ok(out)
}

/// `points` are (ts, used_fraction) ascending within one reset window; the burn is measured
/// since the last drop (a reset not reflected in resets_at).
fn forecast(provider: &str, window: &str, points: &[(i64, f64)], resets_at: Option<i64>) -> QuotaStatus {
    let start = points.windows(2).rposition(|w| w[1].1 < w[0].1).map_or(0, |i| i + 1);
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
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BudgetStatus {
    /// daily | monthly | project
    pub scope: String,
    pub project_id: Option<i64>,
    /// Local midnight / first of month; 0 for project (lifetime) budgets.
    pub period_start: i64,
    pub limit_usd: f64,
    pub spent_usd: f64,
    pub exceeded: bool,
}

/// Budgets from settings `budget_daily_usd` / `budget_monthly_usd` (numbers, local calendar periods)
/// and per-project lifetime `projects.budget_usd`.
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
        ("monthly", "budget_monthly_usd", local_ms(today.with_day(1).unwrap())),
    ];
    let mut out = Vec::new();
    for (scope, key, start) in periods {
        if let Some(limit) = core.db.setting::<f64>(key)? {
            let spent: f64 = core.db.with(|c| {
                Ok(c.query_row("SELECT COALESCE(SUM(cost_total), 0) FROM requests WHERE ts >= ?1", [start], |r| r.get(0))?)
            })?;
            out.push(BudgetStatus {
                scope: scope.into(),
                project_id: None,
                period_start: start,
                limit_usd: limit,
                spent_usd: spent,
                exceeded: spent >= limit,
            });
        }
    }
    let projects = query(
        core,
        "SELECT p.id, p.budget_usd, COALESCE((SELECT SUM(cost_total) FROM requests WHERE project_id = p.id), 0)
         FROM projects p WHERE p.budget_usd IS NOT NULL ORDER BY p.id",
        Vec::new(),
        |r| {
            let limit: f64 = r.get(1)?;
            let spent: f64 = r.get(2)?;
            Ok(BudgetStatus {
                scope: "project".into(),
                project_id: r.get(0)?,
                period_start: 0,
                limit_usd: limit,
                spent_usd: spent,
                exceeded: spent >= limit,
            })
        },
    )?;
    out.extend(projects);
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
    /// Current memory count per layer.
    pub layers: Vec<(String, i64)>,
    /// search_hit / (search_hit + search_miss)
    pub search_hit_rate: f64,
    pub forget_runs: i64,
}

/// Memory ops and counts. Uses `from`/`to` and `bot_id`.
pub fn memory(core: &Core, f: &Filter) -> anyhow::Result<MemoryStats> {
    let scope = Filter { from: f.from, to: f.to, bot_id: f.bot_id, ..Default::default() };
    let (w, p) = scope.clause("m.ts", "m.");
    let ops = query(
        core,
        &format!("SELECT m.op, m.layer, SUM(m.n) FROM memory_ops m WHERE {w} GROUP BY m.op, m.layer ORDER BY m.op, m.layer"),
        p,
        |r| Ok(MemoryOpRow { op: r.get(0)?, layer: r.get(1)?, n: r.get(2)? }),
    )?;
    let bot: Vec<Value> = f.bot_id.map(Value::from).into_iter().collect();
    let bot_cond = if f.bot_id.is_some() { "bot_id = ?" } else { "1=1" };
    let layers = query(
        core,
        &format!("SELECT layer, COUNT(*) FROM memories WHERE {bot_cond} GROUP BY layer ORDER BY layer"),
        bot.clone(),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (wa, pa) = scope.clause("a.ts", "a.");
    let forget_runs = query(core, &format!("SELECT COUNT(*) FROM forget_audit a WHERE {wa}"), pa, |r| r.get(0))?.remove(0);
    let sum = |op: &str| ops.iter().filter(|o| o.op == op).map(|o| o.n).sum::<i64>() as f64;
    let search_hit_rate = ratio(sum("search_hit"), sum("search_hit") + sum("search_miss"));
    Ok(MemoryStats { ops, layers, search_hit_rate, forget_runs })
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
    pub issue_id: Option<i64>,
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

const REQUEST_COLS: &str = "r.id, r.ts, r.thread_id, r.epoch, r.thread_kind, r.bot_id, r.project_id, r.issue_id, r.provider, r.model, r.api,
    r.stop_reason, r.error_kind, r.http_status, r.retries, r.duration_ms, r.ttft_ms,
    r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens,
    r.cost_input, r.cost_output, r.cost_cache_read, r.cost_cache_write, r.cost_total, r.cost_no_cache,
    r.context_window, r.sections, r.prefix_hashes, r.cache_break, r.cache_miss_cost";

fn request_row(r: &rusqlite::Row) -> rusqlite::Result<RequestRow> {
    let sections: String = r.get(28)?;
    let hashes: String = r.get(29)?;
    Ok(RequestRow {
        id: r.get(0)?,
        ts: r.get(1)?,
        thread_id: r.get(2)?,
        epoch: r.get(3)?,
        thread_kind: r.get(4)?,
        bot_id: r.get(5)?,
        project_id: r.get(6)?,
        issue_id: r.get(7)?,
        provider: r.get(8)?,
        model: r.get(9)?,
        api: r.get(10)?,
        stop_reason: r.get(11)?,
        error_kind: r.get(12)?,
        http_status: r.get(13)?,
        retries: r.get(14)?,
        duration_ms: r.get(15)?,
        ttft_ms: r.get(16)?,
        input_tokens: r.get(17)?,
        output_tokens: r.get(18)?,
        cache_read_tokens: r.get(19)?,
        cache_write_tokens: r.get(20)?,
        cost_input: r.get(21)?,
        cost_output: r.get(22)?,
        cost_cache_read: r.get(23)?,
        cost_cache_write: r.get(24)?,
        cost_total: r.get(25)?,
        cost_no_cache: r.get(26)?,
        context_window: r.get(27)?,
        sections: serde_json::from_str(&sections).unwrap_or_default(),
        prefix_hashes: serde_json::from_str(&hashes).unwrap_or_default(),
        cache_break: r.get(30)?,
        cache_miss_cost: r.get(31)?,
    })
}

/// Newest first.
pub fn requests(core: &Core, f: &Filter, limit: i64, offset: i64) -> anyhow::Result<Vec<RequestRow>> {
    let (w, mut p) = f.clause("r.ts", "r.");
    p.push(limit.into());
    p.push(offset.into());
    query(core, &format!("SELECT {REQUEST_COLS} FROM requests r WHERE {w} ORDER BY r.id DESC LIMIT ? OFFSET ?"), p, request_row)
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
pub fn request_detail(core: &Core, id: i64) -> anyhow::Result<Option<(RequestRow, Vec<ToolCallRow>)>> {
    let Some(req) = query(core, &format!("SELECT {REQUEST_COLS} FROM requests r WHERE r.id = ?"), vec![id.into()], request_row)?
        .pop()
    else {
        return Ok(None);
    };
    let tools = query(
        core,
        "SELECT id, ts, tool, duration_ms, is_error, args_chars, result_chars, truncated FROM tool_calls WHERE request_id = ? ORDER BY id",
        vec![id.into()],
        |r| {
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
        },
    )?;
    Ok(Some((req, tools)))
}

/// CSV of `requests` or `tool_calls` rows matching the filter (all columns, header first).
pub fn export_csv(core: &Core, table: &str, f: &Filter) -> anyhow::Result<String> {
    let sql = match table {
        "requests" => {
            let (w, p) = f.clause("r.ts", "r.");
            (format!("SELECT r.* FROM requests r WHERE {w} ORDER BY r.id"), p)
        }
        "tool_calls" => {
            let (w, p) = f.clause("t.ts", "r.");
            (format!("SELECT t.* FROM tool_calls t LEFT JOIN requests r ON r.id = t.request_id WHERE {w} ORDER BY t.id"), p)
        }
        other => anyhow::bail!("cannot export {other}"),
    };
    core.db.with(|c| {
        let mut st = c.prepare(&sql.0)?;
        let mut out = st.column_names().iter().map(|n| csv_field(n)).collect::<Vec<_>>().join(",");
        out.push('\n');
        let cols = st.column_count();
        let mut rows = st.query(rusqlite::params_from_iter(sql.1))?;
        while let Some(row) = rows.next()? {
            let fields: Vec<String> = (0..cols)
                .map(|i| match row.get_ref(i) {
                    Ok(rusqlite::types::ValueRef::Integer(v)) => v.to_string(),
                    Ok(rusqlite::types::ValueRef::Real(v)) => v.to_string(),
                    Ok(rusqlite::types::ValueRef::Text(v)) => csv_field(&String::from_utf8_lossy(v)),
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
    if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_owned() }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use router::{Cost, ModelCost};

    use super::*;

    fn core() -> Arc<Core> {
        let dir = std::env::temp_dir().join(format!("herness-stats-{}", std::process::id()));
        Core::open_in_memory(dir, Arc::new(router::ScriptedLlm::new([])), Arc::new(router::Catalog::from_models(vec![]))).unwrap()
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
            cost: ModelCost { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 },
            context_window: 200_000,
            max_tokens: 8192,
            headers: Default::default(),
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
        let cost = Cost { total: cost.input + cost.output + cost.cache_read + cost.cache_write, ..cost };
        Message::Assistant {
            content: vec![],
            provider: "anthropic".into(),
            model: "claude".into(),
            api: "anthropic-messages".into(),
            usage: Usage { input, output, cache_read: read, cache_write: write, cost },
            stop_reason: stop,
            error: None,
            timestamp: 0,
        }
    }

    fn hashes(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn record(core: &Core, thread: Option<i64>, msg: &Message, metrics: &RequestMetrics, h: &BTreeMap<String, String>) -> i64 {
        let attribution = Attribution { thread_kind: "bot".into(), bot_id: Some(1), project_id: None, issue_id: None };
        let sections = BTreeMap::from([("system".to_string(), 1000u64), ("history".to_string(), 9000)]);
        record_request(
            core,
            &RequestRecord { thread_id: thread, attribution: &attribution, model: &model(), message: msg, metrics, sections: &sections, prefix_hashes: h },
        )
        .unwrap()
    }

    #[test]
    fn cost_no_cache_and_cache_break() {
        let core = core();
        let metrics = RequestMetrics { duration_ms: 2000, ttft_ms: Some(500), ..Default::default() };
        let first = record(&core, Some(9), &assistant(100, 50, 0, 10_000, StopReason::Stop), &metrics, &hashes(&[("tools", "a"), ("system", "b"), ("memory", "c")]));
        let second = record(&core, Some(9), &assistant(100, 50, 10_000, 0, StopReason::ToolUse), &metrics, &hashes(&[("tools", "a"), ("system", "b"), ("memory", "c")]));
        let third = record(&core, Some(9), &assistant(10_100, 50, 0, 0, StopReason::Stop), &metrics, &hashes(&[("tools", "a"), ("system", "X"), ("memory", "Y")]));
        let fourth = record(&core, Some(9), &assistant(10, 5, 0, 0, StopReason::Stop), &metrics, &hashes(&[("tools", "a"), ("system", "X"), ("memory", "Y"), ("zz", "1")]));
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

        let other = record(&core, Some(10), &assistant(1, 1, 0, 0, StopReason::Stop), &metrics, &hashes(&[("system", "Q")]));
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
        let ok = RequestMetrics { duration_ms: 3000, ttft_ms: Some(1000), http_status: Some(200), ..Default::default() };
        let rate_limited = RequestMetrics { duration_ms: 100, ttft_ms: None, http_status: Some(429), retries: 2, ..Default::default() };
        record(&core, Some(1), &assistant(1000, 200, 0, 0, StopReason::Stop), &ok, &BTreeMap::new());
        record(&core, Some(1), &assistant(200, 200, 800, 0, StopReason::Stop), &ok, &BTreeMap::new());
        record(&core, Some(1), &assistant(0, 0, 0, 0, StopReason::Error), &rate_limited, &BTreeMap::new());
        record_tool(&core, &ToolRecord { request_id: Some(1), thread_id: 1, issue_id: None, tool: "read", duration_ms: 10, is_error: false, args_chars: 20, result_chars: 1000, truncated: false }).unwrap();
        record_tool(&core, &ToolRecord { request_id: Some(1), thread_id: 1, issue_id: None, tool: "read", duration_ms: 30, is_error: true, args_chars: 20, result_chars: 50, truncated: true }).unwrap();

        let o = overview(&core, &Filter::default()).unwrap();
        assert_eq!((o.requests, o.errors, o.input_tokens, o.output_tokens, o.cache_read_tokens), (3, 1, 1200, 400, 800));
        assert!((o.error_rate - 1.0 / 3.0).abs() < 1e-9);
        assert!((o.cache_read_rate - 800.0 / 2000.0).abs() < 1e-9);
        assert!((o.cache_savings - 800.0 * (3.0 - 0.3) / 1e6).abs() < 1e-9);
        // 400 output tokens over 2 x 2s of generation.
        assert!((o.output_tokens_per_s - 100.0).abs() < 1e-9);
        assert_eq!(o.avg_ttft_ms, Some(1000.0));

        let none = overview(&core, &Filter { provider: Some("openai".into()), ..Default::default() }).unwrap();
        assert_eq!(none.requests, 0);
        let m = overview(&core, &Filter { model: Some("anthropic/claude".into()), ..Default::default() }).unwrap();
        assert_eq!(m.requests, 3);

        let by_model = breakdown(&core, &Filter::default(), "model").unwrap();
        assert_eq!(by_model.len(), 1);
        assert_eq!(by_model[0].key, "anthropic/claude");
        assert_eq!(time_series(&core, &Filter::default(), 86_400_000).unwrap().iter().map(|p| p.totals.requests).sum::<i64>(), 3);

        let health = provider_health(&core, &Filter::default()).unwrap();
        assert_eq!((health[0].http_429, health[0].retries, health[0].p50_duration_ms), (1, 2, Some(3000)));

        let t = tools(&core, &Filter::default()).unwrap();
        assert_eq!((t[0].calls, t[0].errors, t[0].p50_ms, t[0].p95_ms), (2, 1, Some(10), Some(30)));
        assert_eq!(t[0].truncation_rate, 0.5);

        let csv = export_csv(&core, "requests", &Filter::default()).unwrap();
        assert_eq!(csv.lines().count(), 4);
        assert!(csv.starts_with("id,ts,thread_id,epoch,"));
        assert_eq!(export_csv(&core, "tool_calls", &Filter::default()).unwrap().lines().count(), 3);
    }

    #[test]
    fn issue_metrics_and_leaderboard() {
        let core = core();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO projects (id, name, path, created_at) VALUES (1, 'p', '/tmp/p', 0);
                     INSERT INTO issues (id, project_id, title, labels, state, attempts, created_at, started_at, finished_at) VALUES
                       (1, 1, 'a', '[\"bug\"]', 'done',   1, 0,    100,  1100),
                       (2, 1, 'b', '[\"bug\"]', 'failed', 3, 0,    100,  5000),
                       (3, 1, 'c', '[]',        'done',   2, 1000, 1500, 4000),
                       (4, 1, 'd', '[]',        'running',1, 0,    100,  NULL);
                     INSERT INTO issue_transitions (ts, issue_id, project_id, from_state, to_state) VALUES
                       (10, 1, 1, 'running', 'needs_input'), (20, 1, 1, 'needs_input', 'running'),
                       (30, 1, 1, 'running', 'review'), (40, 1, 1, 'review', 'queued'),
                       (50, 1, 1, 'review', 'done');",
                )?;
                for (issue, model, cost) in [(1, "claude", 1.0), (2, "claude", 2.0), (3, "gpt", 0.5), (3, "claude", 0.1)] {
                    c.execute(
                        "INSERT INTO requests (ts, thread_kind, project_id, issue_id, provider, model, api, stop_reason, duration_ms,
                           input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output, cost_cache_read,
                           cost_cache_write, cost_total, cost_no_cache, context_window)
                         VALUES (0, 'worker', 1, ?1, 'x', ?2, 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, ?3, ?3, 1)",
                        rusqlite::params![issue, model, cost],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let s = issues(&core, &Filter::default()).unwrap();
        assert_eq!((s.finished, s.done, s.failed), (3, 2, 1));
        assert!((s.success_rate - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(s.avg_time_to_done_ms, Some((1100.0 + 3000.0) / 2.0));
        assert!((s.cost_per_issue - 3.6 / 3.0).abs() < 1e-9);
        assert!((s.cost_per_merged_issue.unwrap() - 1.8).abs() < 1e-9);
        assert_eq!(s.avg_attempts, Some(2.0));
        assert_eq!((s.needs_input, s.review_rejections), (1, 1));

        let board = leaderboard(&core, &Filter::default()).unwrap();
        let row = |label: &str, model: &str| board.iter().find(|r| r.label == label && r.model == model).unwrap().clone();
        assert_eq!((row("*", "x/claude").issues, row("*", "x/claude").done), (2, 1));
        assert_eq!((row("*", "x/gpt").issues, row("*", "x/gpt").success_rate), (1, 1.0));
        assert!((row("*", "x/gpt").avg_cost - 0.6).abs() < 1e-9);
        assert_eq!(row("bug", "x/claude").issues, 2);
        assert_eq!(board.len(), 3);
    }

    #[test]
    fn quota_forecast() {
        let h = 3_600_000;
        // 0.2 -> 0.4 over 2h: 0.1/h, 6h to exhaustion, reset in 4h.
        let q = forecast("anthropic", "5h", &[(0, 0.2), (h, 0.3), (2 * h, 0.4)], Some(6 * h));
        assert!((q.burn_per_hour.unwrap() - 0.1).abs() < 1e-9);
        assert_eq!(q.exhausts_at, Some(8 * h));
        assert_eq!(q.exhausts_before_reset, Some(false));
        // A drop restarts the measurement.
        let q = forecast("anthropic", "5h", &[(0, 0.9), (h, 0.1), (2 * h, 0.6)], Some(3 * h));
        assert!((q.burn_per_hour.unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(q.exhausts_before_reset, Some(true));
        let q = forecast("anthropic", "5h", &[(0, 0.5)], None);
        assert_eq!((q.burn_per_hour, q.exhausts_at), (None, None));

        let core = core();
        record_quota(&core, &[router::quota::QuotaWindow { provider: "codex".into(), window: "weekly".into(), used_fraction: 0.3, resets_at: None }]).unwrap();
        let all = quota(&core).unwrap();
        assert_eq!((all.len(), all[0].used_fraction), (1, 0.3));
    }

    #[test]
    fn budgets_and_memory() {
        let core = core();
        core.db.set_setting("budget_monthly_usd", &5.0).unwrap();
        let m = assistant(1_000_000, 0, 0, 0, StopReason::Stop);
        record(&core, None, &m, &RequestMetrics::default(), &BTreeMap::new());
        let b = budgets(&core).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!((b[0].scope.as_str(), b[0].spent_usd, b[0].exceeded), ("monthly", 3.0, false));

        record_memory_op(&core, Some(1), "search_hit", Some("log"), 3).unwrap();
        record_memory_op(&core, Some(1), "search_miss", None, 1).unwrap();
        let s = memory(&core, &Filter { bot_id: Some(1), ..Default::default() }).unwrap();
        assert_eq!(s.ops.len(), 2);
        assert_eq!(s.search_hit_rate, 0.75);
    }
}

/// `cargo test -p herness-core --release stats::bench -- --ignored --nocapture`
#[cfg(test)]
mod bench {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    #[test]
    #[ignore]
    fn queries_on_1m_requests() {
        let dir = std::env::temp_dir().join("herness-stats-bench");
        let core =
            Core::open_in_memory(dir, Arc::new(router::ScriptedLlm::new([])), Arc::new(router::Catalog::from_models(vec![]))).unwrap();
        core.db
            .with(|c| {
                c.execute_batch(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000000)
                     INSERT INTO requests (ts, thread_id, epoch, thread_kind, bot_id, project_id, provider, model, api, stop_reason,
                       duration_ms, ttft_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                       cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window, cache_break, cache_miss_cost)
                     SELECT i * 2600, i % 500, i % 7, CASE i % 3 WHEN 0 THEN 'bot' ELSE 'worker' END, i % 10, i % 20,
                       'p' || (i % 5), 'm' || (i % 12), 'a', CASE WHEN i % 50 = 0 THEN 'error' ELSE 'stop' END,
                       1000 + i % 5000, 300 + i % 700, 500, 200, 20000, 1000, 0.001, 0.003, 0.0006, 0.0037, 0.0083, 0.07, 200000,
                       CASE WHEN i % 100 = 0 THEN 'system' END, 0.0
                     FROM n;",
                )?;
                Ok(())
            })
            .unwrap();
        let all = Filter::default();
        let month = Filter { from: Some(2_600_000_000 - 30 * 86_400_000), project_id: Some(3), ..Default::default() };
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
            println!("{name}: overview {o:?}, daily series {s:?}, by model {b:?}, cache diagnostics {c:?}");
        }
    }
}
