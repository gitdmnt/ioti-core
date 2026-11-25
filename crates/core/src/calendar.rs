//! OWNER: StatsNotify. Activity calendar: which bot worked on what, and when.
//!
//! Intervals are derived at query time from rows that already exist. Titles and names are read from the main
//! tables by id, so the stats rows stay numbers only.
//! - `task`: `tasks.started_at` (fallback: first request on the task thread) to `finished_at`, or now while active.
//! - `main`: requests on a bot's own thread (`thread_kind = 'bot'`), merged into sessions while the gap between
//!   calls stays under [`SESSION_GAP_MS`]. A call spans `ts - duration_ms` to `ts` (`ts` is written at the end).
//! - `worker`: the `running` segments of an issue from `issue_transitions` (fallback: `issues.started_at` to
//!   `finished_at`), on the project's lead bot lane.

use std::collections::BTreeMap;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::{Core, now_ms};

/// Calls closer than this belong to one main-thread session.
pub const SESSION_GAP_MS: i64 = 5 * 60_000;
/// How far before `from` main-thread calls are read, so a session crossing `from` keeps its real start.
const LOOKBACK_MS: i64 = 6 * 3_600_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Interval {
    /// task | main | worker
    pub kind: String,
    pub bot_id: Option<i64>,
    pub bot_name: Option<String>,
    pub project_id: Option<i64>,
    pub project_name: Option<String>,
    pub task_id: Option<i64>,
    pub issue_id: Option<i64>,
    pub title: String,
    /// Clipped to the queried range (unix ms).
    pub start: i64,
    pub end: i64,
    /// Unclipped.
    pub span_start: i64,
    pub span_end: i64,
    /// Task status or issue state; "" for main sessions.
    pub status: String,
    /// True while the interval runs up to now.
    pub running: bool,
    pub model: Option<String>,
    pub role: Option<String>,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost: f64,
}

/// One LLM call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Call {
    pub start: i64,
    pub end: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost: f64,
    /// provider/model
    pub model: String,
}

/// Merges calls (any order) into sessions while the gap stays under `gap`. Returns (session, call count);
/// the session keeps the last call's model.
pub fn merge_calls(mut calls: Vec<Call>, gap: i64) -> Vec<(Call, i64)> {
    calls.sort_by_key(|c| c.start);
    let mut out: Vec<(Call, i64)> = Vec::new();
    for c in calls {
        match out.last_mut() {
            Some((s, n)) if c.start - s.end < gap => {
                s.end = s.end.max(c.end);
                s.input_tokens += c.input_tokens;
                s.output_tokens += c.output_tokens;
                s.cost += c.cost;
                s.model = c.model;
                *n += 1;
            }
            _ => out.push((c, 1)),
        }
    }
    out
}

/// (start, end, running) of a task, or None when it never ran. `first_call`: start of the first request
/// on the task thread.
pub fn task_span(
    started_at: Option<i64>,
    first_call: Option<i64>,
    finished_at: Option<i64>,
    updated_at: i64,
    status: &str,
    now: i64,
) -> Option<(i64, i64, bool)> {
    // ponytail: rows from before `tasks.started_at` fall back to the first request; a task re-run by a later
    // message spans the idle gap between its turns.
    let start = started_at.or(first_call)?;
    let (end, running) = match finished_at {
        Some(f) => (f, false),
        None if matches!(status, "queued" | "thinking" | "working") => (now, true),
        None => (updated_at, false),
    };
    Some((start, end.max(start), running))
}

/// `running` segments (start, end, open) from an issue's transitions in ts order. The open one runs to `now`.
pub fn running_segments(transitions: &[(i64, String)], now: i64) -> Vec<(i64, i64, bool)> {
    let mut out = Vec::new();
    let mut open: Option<i64> = None;
    for (ts, to) in transitions {
        if let Some(s) = open.take() {
            out.push((s, *ts, false));
        }
        if to == "running" {
            open = Some(*ts);
        }
    }
    if let Some(s) = open {
        out.push((s, now.max(s), true));
    }
    out
}

/// Sets `start`/`end` to the span clipped to `[from, to)`; None when it lies outside.
/// A zero-length interval at `from` is kept.
pub fn clip(mut iv: Interval, from: i64, to: i64) -> Option<Interval> {
    let outside =
        iv.span_start >= to || iv.span_end < from || (iv.span_end == from && iv.span_start < from);
    if outside {
        return None;
    }
    iv.start = iv.span_start.max(from);
    iv.end = iv.span_end.min(to);
    Some(iv)
}

/// All activity overlapping `[from, to)` (unix ms), sorted by start.
pub fn calendar(core: &Core, from: i64, to: i64) -> anyhow::Result<Vec<Interval>> {
    calendar_at(core, from, to, now_ms())
}

fn calendar_at(core: &Core, from: i64, to: i64, now: i64) -> anyhow::Result<Vec<Interval>> {
    let mut out = Vec::new();
    core.db.with(|c| {
        out.extend(tasks(c, from, to, now)?);
        out.extend(main_sessions(c, from, to)?);
        out.extend(workers(c, from, to, now)?);
        Ok(())
    })?;
    let mut out: Vec<Interval> = out
        .into_iter()
        .filter_map(|iv| clip(iv, from, to))
        .collect();
    out.sort_by_key(|iv| (iv.start, iv.end));
    Ok(out)
}

fn tasks(c: &rusqlite::Connection, from: i64, to: i64, now: i64) -> anyhow::Result<Vec<Interval>> {
    let mut st = c.prepare(
        "SELECT t.id, t.bot_id, b.name, t.project_id, p.name, t.title, t.status, t.model, t.role,
                t.updated_at, t.finished_at, t.started_at,
                MIN(r.ts - r.duration_ms), COUNT(r.id), COALESCE(SUM(r.input_tokens), 0),
                COALESCE(SUM(r.output_tokens), 0), COALESCE(SUM(r.cost_total), 0)
         FROM tasks t JOIN bots b ON b.id = t.bot_id LEFT JOIN projects p ON p.id = t.project_id
           LEFT JOIN requests r ON r.thread_id = t.thread_id
         WHERE t.created_at < ?1 AND (t.finished_at IS NULL OR t.finished_at >= ?2)
         GROUP BY t.id",
    )?;
    let rows = st.query_map(params![to, from], |r| {
        let status: String = r.get(6)?;
        let span = task_span(r.get(11)?, r.get(12)?, r.get(10)?, r.get(9)?, &status, now);
        let Some((span_start, span_end, running)) = span else {
            return Ok(None);
        };
        Ok(Some(Interval {
            kind: "task".into(),
            task_id: Some(r.get(0)?),
            bot_id: Some(r.get(1)?),
            bot_name: Some(r.get(2)?),
            project_id: r.get(3)?,
            project_name: r.get(4)?,
            title: r.get(5)?,
            status,
            model: Some(r.get(7)?),
            role: r.get(8)?,
            span_start,
            span_end,
            running,
            requests: r.get(13)?,
            input_tokens: r.get(14)?,
            output_tokens: r.get(15)?,
            cost: r.get(16)?,
            ..Default::default()
        }))
    })?;
    let mut out = Vec::new();
    for iv in rows {
        out.extend(iv?);
    }
    Ok(out)
}

fn main_sessions(c: &rusqlite::Connection, from: i64, to: i64) -> anyhow::Result<Vec<Interval>> {
    let mut st = c.prepare(
        "SELECT r.bot_id, r.ts - r.duration_ms, r.ts, r.input_tokens, r.output_tokens, r.cost_total,
                r.provider || '/' || r.model
         FROM requests r
         WHERE r.thread_kind = 'bot' AND r.bot_id IS NOT NULL AND r.ts >= ?1 AND r.ts - r.duration_ms < ?2",
    )?;
    let mut by_bot: BTreeMap<i64, Vec<Call>> = BTreeMap::new();
    let rows = st.query_map(params![from - LOOKBACK_MS, to], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            Call {
                start: r.get(1)?,
                end: r.get(2)?,
                input_tokens: r.get(3)?,
                output_tokens: r.get(4)?,
                cost: r.get(5)?,
                model: r.get(6)?,
            },
        ))
    })?;
    for row in rows {
        let (bot, call) = row?;
        by_bot.entry(bot).or_default().push(call);
    }
    let mut name = c.prepare("SELECT name FROM bots WHERE id = ?1")?;
    let mut out = Vec::new();
    for (bot, calls) in by_bot {
        // A deleted bot keeps its stats rows; its lane shows the id only.
        let bot_name: Option<String> = name.query_row([bot], |r| r.get(0)).ok();
        for (s, n) in merge_calls(calls, SESSION_GAP_MS) {
            out.push(Interval {
                kind: "main".into(),
                bot_id: Some(bot),
                bot_name: bot_name.clone(),
                title: "main thread".into(),
                span_start: s.start,
                span_end: s.end,
                model: Some(s.model),
                requests: n,
                input_tokens: s.input_tokens,
                output_tokens: s.output_tokens,
                cost: s.cost,
                ..Default::default()
            });
        }
    }
    Ok(out)
}

fn workers(
    c: &rusqlite::Connection,
    from: i64,
    to: i64,
    now: i64,
) -> anyhow::Result<Vec<Interval>> {
    let mut st = c.prepare(
        "SELECT i.id, i.project_id, p.name, p.bot_id, b.name, i.title, i.state, i.model, i.started_at, i.finished_at
         FROM issues i JOIN projects p ON p.id = i.project_id LEFT JOIN bots b ON b.id = p.bot_id
         WHERE i.started_at IS NOT NULL AND i.started_at < ?1 AND (i.finished_at IS NULL OR i.finished_at >= ?2
           OR EXISTS (SELECT 1 FROM issue_transitions t WHERE t.issue_id = i.id AND t.ts >= ?2))",
    )?;
    let issues = st
        .query_map(params![to, from], |r| {
            Ok((
                Interval {
                    kind: "worker".into(),
                    issue_id: Some(r.get(0)?),
                    project_id: Some(r.get(1)?),
                    project_name: Some(r.get(2)?),
                    bot_id: r.get(3)?,
                    bot_name: r.get(4)?,
                    title: r.get(5)?,
                    status: r.get(6)?,
                    model: r.get(7)?,
                    ..Default::default()
                },
                r.get::<_, i64>(8)?,
                r.get::<_, Option<i64>>(9)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut trans =
        c.prepare("SELECT ts, to_state FROM issue_transitions WHERE issue_id = ?1 ORDER BY ts")?;
    let mut usage = c.prepare(
        "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cost_total), 0)
         FROM requests WHERE issue_id = ?1 AND ts >= ?2 AND ts <= ?3",
    )?;
    let mut out = Vec::new();
    for (base, started, finished) in issues {
        let id = base.issue_id.unwrap_or_default();
        let t = trans
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(i64, String)>, _>>()?;
        let mut segs = running_segments(&t, now);
        if t.is_empty() {
            // ponytail: issues without transitions only have started_at/finished_at (one span for all attempts).
            match finished {
                Some(f) => segs.push((started, f.max(started), false)),
                None if base.status == "running" => segs.push((started, now.max(started), true)),
                None => {}
            }
        }
        for (s, e, running) in segs {
            let (requests, input_tokens, output_tokens, cost) = usage
                .query_row(params![id, s, e], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
            out.push(Interval {
                span_start: s,
                span_end: e,
                running,
                requests,
                input_tokens,
                output_tokens,
                cost,
                ..base.clone()
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn call(start: i64, end: i64) -> Call {
        Call {
            start,
            end,
            input_tokens: 10,
            output_tokens: 1,
            cost: 0.5,
            model: format!("p/m{start}"),
        }
    }

    #[test]
    fn merges_calls_under_the_gap() {
        // Out of order on purpose: 100..200 and 250..300 merge (gap 50), 400..500 starts a new session (gap 100).
        let s = merge_calls(vec![call(400, 500), call(100, 200), call(250, 300)], 100);
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].0.start, s[0].0.end, s[0].1), (100, 300, 2));
        assert_eq!((s[0].0.input_tokens, s[0].0.cost), (20, 1.0));
        assert_eq!(s[0].0.model, "p/m250", "the session keeps the last model");
        assert_eq!((s[1].0.start, s[1].0.end, s[1].1), (400, 500, 1));
        // A call inside an earlier long one does not shrink the session.
        let s = merge_calls(vec![call(0, 1000), call(10, 20)], 5);
        assert_eq!((s.len(), s[0].0.end, s[0].1), (1, 1000, 2));
        assert!(merge_calls(vec![], 5).is_empty());
    }

    #[test]
    fn task_spans() {
        // Running tasks reach now.
        assert_eq!(
            task_span(Some(10), None, None, 20, "working", 99),
            Some((10, 99, true))
        );
        assert_eq!(
            task_span(Some(10), None, None, 20, "queued", 99),
            Some((10, 99, true))
        );
        assert_eq!(
            task_span(Some(10), Some(12), Some(50), 50, "done", 99),
            Some((10, 50, false))
        );
        // Rows from before started_at fall back to the first request.
        assert_eq!(
            task_span(None, Some(12), Some(50), 50, "done", 99),
            Some((12, 50, false))
        );
        // Never ran: queued, or cancelled while queued.
        assert_eq!(task_span(None, None, None, 20, "queued", 99), None);
        assert_eq!(task_span(None, None, Some(30), 30, "cancelled", 99), None);
        // Inactive without finished_at ends at the last update.
        assert_eq!(
            task_span(Some(10), None, None, 40, "other", 99),
            Some((10, 40, false))
        );
    }

    #[test]
    fn running_segments_from_transitions() {
        let t = |v: &[(i64, &str)]| {
            v.iter()
                .map(|(ts, s)| (*ts, s.to_string()))
                .collect::<Vec<_>>()
        };
        let segs = running_segments(
            &t(&[
                (1, "queued"),
                (2, "running"),
                (5, "needs_input"),
                (7, "queued"),
                (8, "running"),
                (9, "review"),
            ]),
            100,
        );
        assert_eq!(segs, vec![(2, 5, false), (8, 9, false)]);
        assert_eq!(
            running_segments(&t(&[(1, "queued"), (3, "running")]), 100),
            vec![(3, 100, true)]
        );
        assert!(running_segments(&t(&[(1, "open")]), 100).is_empty());
    }

    #[test]
    fn clips_to_the_range() {
        let iv = |s, e| Interval {
            span_start: s,
            span_end: e,
            ..Default::default()
        };
        let c = clip(iv(5, 50), 10, 20).unwrap();
        assert_eq!((c.start, c.end, c.span_start, c.span_end), (10, 20, 5, 50));
        let c = clip(iv(12, 15), 10, 20).unwrap();
        assert_eq!((c.start, c.end), (12, 15));
        assert!(clip(iv(0, 10), 10, 20).is_none(), "ends exactly at from");
        assert!(
            clip(iv(20, 30), 10, 20).is_none(),
            "starts at to (exclusive)"
        );
        assert!(clip(iv(0, 5), 10, 20).is_none());
        assert!(clip(iv(10, 10), 10, 20).is_some(), "zero-length at from");
    }

    #[test]
    fn derives_intervals_from_the_db() {
        let core = Core::open_in_memory(
            std::env::temp_dir().join("harness-calendar-test"),
            Arc::new(router::ScriptedLlm::new([])),
            Arc::new(router::Catalog::from_models(vec![])),
        )
        .unwrap();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'Ada', 'p/m', 0);
                     INSERT INTO projects(id, name, path, bot_id, created_at) VALUES (1, 'proj', '/tmp', 1, 0);
                     INSERT INTO threads(id, kind, bot_id, created_at) VALUES (10, 'task', 1, 0), (11, 'bot', 1, 0), (12, 'task', 1, 0);
                     INSERT INTO tasks(id, bot_id, thread_id, project_id, title, model, status, created_at, updated_at, finished_at, started_at)
                       VALUES (1, 1, 10, 1, 'build it', 'p/m', 'done', 1000, 5000, 5000, 1100),
                              (2, 1, 12, NULL, 'still going', 'p/m', 'working', 6000, 6000, NULL, 6100),
                              (3, 1, 12, NULL, 'never ran', 'p/m', 'queued', 6000, 6000, NULL, NULL);
                     INSERT INTO requests(ts, thread_id, thread_kind, bot_id, provider, model, api, stop_reason, duration_ms,
                         input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                         cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                       VALUES (2000, 11, 'bot', 1, 'p', 'm', 'x', 'stop', 500, 1, 1, 0, 0, 0, 0, 0, 0, 0.1, 0, 0),
                              (2600, 11, 'bot', 1, 'p', 'm', 'x', 'stop', 100, 1, 1, 0, 0, 0, 0, 0, 0, 0.1, 0, 0),
                              (900000, 11, 'bot', 1, 'p', 'm', 'x', 'stop', 100, 1, 1, 0, 0, 0, 0, 0, 0, 0.1, 0, 0),
                              (1500, 10, 'task', 1, 'p', 'm', 'x', 'stop', 300, 7, 1, 0, 0, 0, 0, 0, 0, 0.2, 0, 0);
                     INSERT INTO issues(id, project_id, title, state, created_at, started_at) VALUES (1, 1, 'fix bug', 'running', 0, 3000);
                     INSERT INTO issue_transitions(ts, issue_id, project_id, from_state, to_state)
                       VALUES (2900, 1, 1, 'open', 'queued'), (3000, 1, 1, 'queued', 'running');",
                )?;
                Ok(())
            })
            .unwrap();
        let ivs = calendar_at(&core, 0, 10_000, 8000).unwrap();
        let got: Vec<_> = ivs
            .iter()
            .map(|i| (i.kind.as_str(), i.start, i.end))
            .collect();
        assert_eq!(
            got,
            vec![
                ("task", 1100, 5000),
                ("main", 1500, 2600),
                ("worker", 3000, 8000),
                ("task", 6100, 8000)
            ]
        );
        let t = &ivs[0];
        assert_eq!(
            (
                t.title.as_str(),
                t.project_name.as_deref(),
                t.bot_name.as_deref()
            ),
            ("build it", Some("proj"), Some("Ada"))
        );
        assert_eq!((t.requests, t.input_tokens), (1, 7));
        assert_eq!(
            ivs[1].requests, 2,
            "two bot calls 100 ms apart form one session"
        );
        assert!(ivs[2].running && ivs[2].bot_name.as_deref() == Some("Ada"));
        assert!(ivs[3].running);
        // Range clipping keeps the real span.
        let ivs = calendar_at(&core, 2000, 4000, 8000).unwrap();
        let t = ivs.iter().find(|i| i.task_id == Some(1)).unwrap();
        assert_eq!(
            (t.start, t.end, t.span_start, t.span_end),
            (2000, 4000, 1100, 5000)
        );
    }
}
