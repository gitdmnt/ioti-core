//! OWNER: StatsNotify. Activity heatmap above the calendar: one value per cell of caller-given edges.
//!
//! The caller (the UI) sends the cell edges in unix ms, so local days and DST stay on its side.
//! - `agents`: average number of things running at once. A request spans `ts - duration_ms` to `ts` (waiting
//!   for the LLM), and so does a tool call; each adds its overlap with the cell, divided by the cell's
//!   reported time.
//! - `tokens` (all four kinds, as in the overview), `cost` and `requests` go to the cell holding the
//!   request's `ts`, as in `stats::time_series`.
//!
//! A cell is reported from the first recorded row up to now; the rest of it does not count as zero.

use rusqlite::types::Value;
use serde::{Deserialize, Serialize};

use crate::stats::Filter;
use crate::{Core, now_ms};

/// Most cells one call may ask for.
const MAX_CELLS: usize = 2_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Cell {
    pub start: i64,
    pub end: i64,
    /// False when no part of the cell lies between the first recorded row and now.
    pub reported: bool,
    pub agents: f64,
    pub tokens: i64,
    pub cost: f64,
    pub requests: i64,
}

/// A request (`request` true) or a tool call running from `start` to `end`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub start: i64,
    pub end: i64,
    pub request: bool,
    pub tokens: i64,
    pub cost: f64,
}

/// Index of the cell holding `t`, if any.
fn cell_of(edges: &[i64], t: i64) -> Option<usize> {
    let i = edges.partition_point(|&e| e <= t);
    (i > 0 && i < edges.len()).then(|| i - 1)
}

/// Cells between consecutive `edges` (ascending). `data_from`: start of the first recorded row.
pub fn aggregate(edges: &[i64], spans: &[Span], data_from: Option<i64>, now: i64) -> Vec<Cell> {
    let n = edges.len().saturating_sub(1);
    let mut busy = vec![0i64; n];
    let mut cells: Vec<Cell> = edges
        .windows(2)
        .map(|w| Cell {
            start: w[0],
            end: w[1],
            ..Default::default()
        })
        .collect();
    for s in spans {
        if s.request
            && let Some(i) = cell_of(edges, s.end)
        {
            cells[i].tokens += s.tokens;
            cells[i].cost += s.cost;
            cells[i].requests += 1;
        }
        // Split the span at the cell edges it crosses.
        let mut i = edges.partition_point(|&e| e <= s.start).saturating_sub(1);
        while i < n && edges[i] < s.end {
            let part = s.end.min(edges[i + 1]) - s.start.max(edges[i]);
            if part > 0 {
                busy[i] += part;
            }
            i += 1;
        }
    }
    for (c, busy) in cells.iter_mut().zip(busy) {
        let reported = c.end.min(now) - c.start.max(data_from.unwrap_or(i64::MAX));
        c.reported = reported > 0;
        if c.reported {
            c.agents = busy as f64 / reported as f64;
        }
    }
    cells
}

/// Cells between consecutive `edges` (ascending unix ms). Only the attribution filters of `f` apply
/// (bot, project, model, provider, kind); its time range is ignored. Tool calls follow their request.
pub fn heatmap(core: &Core, f: &Filter, edges: &[i64]) -> anyhow::Result<Vec<Cell>> {
    heatmap_at(core, f, edges, now_ms())
}

fn heatmap_at(core: &Core, f: &Filter, edges: &[i64], now: i64) -> anyhow::Result<Vec<Cell>> {
    anyhow::ensure!(
        (2..=MAX_CELLS + 1).contains(&edges.len()),
        "between 1 and {MAX_CELLS} cells"
    );
    anyhow::ensure!(edges.windows(2).all(|w| w[0] < w[1]), "edges must ascend");
    let (from, to) = (edges[0], edges[edges.len() - 1]);
    let f = Filter {
        from: None,
        to: None,
        ..f.clone()
    };
    let (w, p) = f.clause("", "r.");
    let params = |p: &[Value]| {
        let mut all: Vec<Value> = vec![from.into(), to.into()];
        all.extend_from_slice(p);
        all
    };
    let mut spans = Vec::new();
    let data_from = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT r.ts - r.duration_ms, r.ts,
                    r.input_tokens + r.output_tokens + r.cache_read_tokens + r.cache_write_tokens, r.cost_total
             FROM requests r WHERE r.ts >= ? AND r.ts - r.duration_ms < ? AND {w}"
        ))?;
        let rows = st.query_map(rusqlite::params_from_iter(params(&p)), |r| {
            Ok(Span {
                start: r.get(0)?,
                end: r.get(1)?,
                request: true,
                tokens: r.get(2)?,
                cost: r.get(3)?,
            })
        })?;
        for s in rows {
            spans.push(s?);
        }
        let mut st = c.prepare(&format!(
            "SELECT c.ts - c.duration_ms, c.ts FROM tool_calls c LEFT JOIN requests r ON r.id = c.request_id
             WHERE c.ts >= ? AND c.ts - c.duration_ms < ? AND {w}"
        ))?;
        let rows = st.query_map(rusqlite::params_from_iter(params(&p)), |r| {
            Ok(Span {
                start: r.get(0)?,
                end: r.get(1)?,
                ..Default::default()
            })
        })?;
        for s in rows {
            spans.push(s?);
        }
        // Whatever the filters: before this nothing was recorded at all.
        Ok(c.query_row(
            "SELECT MIN(m) FROM (SELECT MIN(ts - duration_ms) AS m FROM requests
                                 UNION ALL SELECT MIN(ts - duration_ms) FROM tool_calls)",
            [],
            |r| r.get::<_, Option<i64>>(0),
        )?)
    })?;
    Ok(aggregate(edges, &spans, data_from, now))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn span(start: i64, end: i64) -> Span {
        Span {
            start,
            end,
            ..Default::default()
        }
    }

    fn req(start: i64, end: i64, tokens: i64, cost: f64) -> Span {
        Span {
            start,
            end,
            request: true,
            tokens,
            cost,
        }
    }

    #[test]
    fn averages_what_runs_at_once() {
        // Two spans covering cell 0..100 whole (2 at once), one covering half of 100..200.
        let cells = aggregate(
            &[0, 100, 200],
            &[span(0, 100), span(0, 100), span(100, 150)],
            Some(0),
            1_000,
        );
        assert_eq!(cells.len(), 2);
        assert_eq!((cells[0].start, cells[0].end), (0, 100));
        assert_eq!(cells[0].agents, 2.0);
        assert_eq!(cells[1].agents, 0.5);
        assert!(cells.iter().all(|c| c.reported));
    }

    #[test]
    fn splits_spans_at_cell_edges() {
        // 50..250 crosses three cells: 50 of 0..100, all of 100..200, 50 of 200..300.
        // A span starting before the first edge and one ending after the last only count their inside part.
        let cells = aggregate(
            &[0, 100, 200, 300],
            &[span(50, 250), span(-100, 10), span(290, 900)],
            Some(-1_000),
            10_000,
        );
        let agents: Vec<f64> = cells.iter().map(|c| c.agents).collect();
        assert_eq!(agents, vec![0.6, 1.0, 0.6]);
        // Cells of uneven length (a DST day) divide by their own length.
        let cells = aggregate(&[0, 100, 300], &[span(0, 300)], Some(0), 10_000);
        assert_eq!((cells[0].agents, cells[1].agents), (1.0, 1.0));
        // A zero-length span adds nothing; a span ending exactly at an edge stays out of the next cell.
        let cells = aggregate(
            &[0, 100, 200],
            &[span(40, 40), span(0, 100)],
            Some(0),
            10_000,
        );
        assert_eq!((cells[0].agents, cells[1].agents), (1.0, 0.0));
    }

    #[test]
    fn counts_requests_where_they_end() {
        // The request runs 90..110 and ends in cell 100..200: its tokens, cost and count go there,
        // while its running time is split 10 / 10.
        let cells = aggregate(
            &[0, 100, 200],
            &[
                req(90, 110, 1_000, 0.25),
                req(150, 160, 5, 0.5),
                span(0, 50),
            ],
            Some(0),
            10_000,
        );
        assert_eq!(
            (cells[0].tokens, cells[0].cost, cells[0].requests),
            (0, 0.0, 0)
        );
        assert_eq!(
            (cells[1].tokens, cells[1].cost, cells[1].requests),
            (1_005, 0.75, 2)
        );
        assert_eq!((cells[0].agents, cells[1].agents), (0.6, 0.2));
        // A request ending at the last edge belongs to no cell.
        let cells = aggregate(&[0, 100], &[req(50, 100, 7, 1.0)], Some(0), 10_000);
        assert_eq!((cells[0].requests, cells[0].agents), (0, 0.5));
    }

    #[test]
    fn unreported_time_is_not_zero() {
        // Data starts at 150 and now is 250: 0..100 is before any data, 300..400 is in the future,
        // and the cells holding either bound average over their reported part only.
        let cells = aggregate(
            &[0, 100, 200, 300, 400],
            &[span(150, 200), span(200, 250)],
            Some(150),
            250,
        );
        let reported: Vec<bool> = cells.iter().map(|c| c.reported).collect();
        assert_eq!(reported, vec![false, true, true, false]);
        assert_eq!((cells[1].agents, cells[2].agents), (1.0, 1.0));
        // Nothing recorded yet: nothing is reported.
        let cells = aggregate(&[0, 100], &[], None, 10_000);
        assert!(!cells[0].reported);
    }

    #[test]
    fn reads_requests_and_tool_calls_with_filters() {
        let core = Core::open_in_memory(
            std::env::temp_dir().join("harness-heatmap-test"),
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (2, 'b', 'p/m', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (11, 2, 0);
                     INSERT INTO requests(id, ts, thread_id, thread_kind, scope_kind, scope_id, provider, model, api, stop_reason,
                         duration_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input,
                         cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                       VALUES (1, 1000, 10, 'bot', 'bot', 1, 'p', 'm', 'x', 'stop', 500, 1, 2, 3, 4, 0, 0, 0, 0, 0.5, 0, 0),
                              (2, 1800, 11, 'worker', 'project', 7, 'p', 'm', 'x', 'stop', 300, 10, 0, 0, 0, 0, 0, 0, 0, 1.0, 0, 0),
                              (3, 9000, 11, 'worker', 'project', 7, 'p', 'm', 'x', 'stop', 100, 10, 0, 0, 0, 0, 0, 0, 0, 1.0, 0, 0);
                     INSERT INTO tool_calls(ts, request_id, thread_id, tool, duration_ms, is_error, args_chars, result_chars)
                       VALUES (1400, 1, 10, 'read', 400, 0, 0, 0),
                              (1900, 2, 11, 'bash', 100, 0, 0, 0);",
                )?;
                Ok(())
            })
            .unwrap();
        let edges = [0, 1000, 2000];
        let all = heatmap_at(&core, &Filter::default(), &edges, 5_000).unwrap();
        // Cell 0..1000: data starts at 500, request 1 runs 500..1000 -> 1 at once over 500 ms. It ends at
        // 1000, so its tokens and cost belong to the next cell.
        assert_eq!((all[0].agents, all[0].requests, all[0].tokens), (1.0, 0, 0));
        // Cell 1000..2000: tool 1000..1400 (400) + request 1500..1800 (300) + tool 1800..1900 (100).
        assert_eq!(
            (all[1].agents, all[1].requests, all[1].tokens, all[1].cost),
            (0.8, 2, 20, 1.5)
        );
        let bot2 = Filter {
            bot_id: Some(2),
            // The filter's own range does not narrow the cells.
            from: Some(1_500),
            ..Default::default()
        };
        let got = heatmap_at(&core, &bot2, &edges, 5_000).unwrap();
        assert_eq!((got[0].agents, got[0].requests), (0.0, 0));
        assert!(got[0].reported, "reported from the first row of any bot");
        assert_eq!(
            (got[1].agents, got[1].requests, got[1].tokens),
            (0.4, 1, 10)
        );
        let proj = Filter {
            project_id: Some(7),
            ..Default::default()
        };
        assert_eq!(heatmap_at(&core, &proj, &edges, 5_000).unwrap(), got);
        assert!(heatmap_at(&core, &Filter::default(), &[0], 0).is_err());
        assert!(heatmap_at(&core, &Filter::default(), &[0, 0], 0).is_err());
    }
}
