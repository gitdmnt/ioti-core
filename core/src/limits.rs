//! OWNER: CoreBots. Usage limit waits. A turn whose request a subscription window refused (Claude 5h or
//! weekly, Codex primary or secondary) does not fail: the agent loop waits until the window resets and sends
//! the same request again. The wait is a `limit_waits` row per thread, so it outlives a restart: the journal
//! resumes the turn, which finds the row and keeps waiting without a new request or a new notification.

use std::time::Duration;

use ioti_router::quota::QuotaWindow;
use ioti_router::{Message, RequestMetrics, StopReason};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{Core, CoreEvent, now_ms};

/// Sent this long after the reset, since provider clocks and reset times are a few seconds apart.
const GRACE_MS: i64 = if cfg!(any(test, feature = "testutil")) {
    0
} else {
    30_000
};
/// When the reset time is unknown (or has passed and the window still refuses): try again this often.
pub const RETRY_MS: i64 = if cfg!(any(test, feature = "testutil")) {
    50
} else {
    10 * 60_000
};
/// Shortest wait, so a reset a few seconds ahead never makes a burst of refused requests.
const MIN_WAIT_MS: i64 = if cfg!(any(test, feature = "testutil")) {
    0
} else {
    60_000
};
/// The sleep wakes this often to check the wall clock (a laptop asleep does not advance tokio's clock).
const TICK: Duration = Duration::from_secs(if cfg!(any(test, feature = "testutil")) {
    0
} else {
    30
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LimitWait {
    pub thread_id: i64,
    pub provider: String,
    /// e.g. "5h", "weekly"
    pub window: String,
    /// When the window reopens (unix ms); None when neither the response nor the stored snapshots name it.
    pub resets_at: Option<i64>,
    /// When the request is sent again (unix ms).
    pub until: i64,
    /// When the thread started waiting.
    pub since: i64,
    /// The provider's error text of the refused request.
    pub error: String,
}

/// The exhausted window that refused this request (HTTP 429 with a window at its limit), if a usage limit is
/// why it failed. Other failures, also with a full window in the headers, end the turn as before.
pub(crate) fn hit<'a>(msg: &Message, metrics: &'a RequestMetrics) -> Option<&'a QuotaWindow> {
    match msg {
        Message::Assistant {
            stop_reason: StopReason::Error,
            ..
        } if metrics.http_status == Some(429) => ioti_router::quota::limit_hit(&metrics.quota),
        _ => None,
    }
}

/// When to send the request again: just after the reset, or `RETRY_MS` from now when the reset is unknown.
pub(crate) fn resume_at(resets_at: Option<i64>, now: i64) -> i64 {
    match resets_at {
        Some(r) if r > now => (r + GRACE_MS).max(now + MIN_WAIT_MS),
        _ => now + RETRY_MS,
    }
}

/// The reset of `provider`/`window` from the stored snapshots, when it is still ahead.
fn stored_reset(core: &Core, provider: &str, window: &str, now: i64) -> Option<i64> {
    crate::stats::quota(core)
        .ok()?
        .into_iter()
        .find(|q| q.provider == provider && q.window == window)
        .and_then(|q| q.resets_at)
        .filter(|&r| r > now)
}

pub fn get(core: &Core, thread_id: i64) -> anyhow::Result<Option<LimitWait>> {
    core.db.with(|c| get_in(c, thread_id))
}

/// `get` on a connection already held.
pub fn get_in(c: &Connection, thread_id: i64) -> anyhow::Result<Option<LimitWait>> {
    let mut stmt = c.prepare_cached(
        "SELECT thread_id, provider, window, resets_at, until, since, error FROM limit_waits WHERE thread_id = ?1",
    )?;
    Ok(stmt
        .query_row([thread_id], |r| {
            Ok(LimitWait {
                thread_id: r.get(0)?,
                provider: r.get(1)?,
                window: r.get(2)?,
                resets_at: r.get(3)?,
                until: r.get(4)?,
                since: r.get(5)?,
                error: r.get(6)?,
            })
        })
        .optional()?)
}

/// Starts (or renews) the wait of `thread_id` for the window `w` that refused its request. True with it when the wait
/// has just begun: a renewed wait (the window still refuses after the wait) has not (`CoreEvent::LimitWait::started`).
pub(crate) fn enter(
    core: &Core,
    thread_id: i64,
    w: &QuotaWindow,
    error: &str,
) -> anyhow::Result<(LimitWait, bool)> {
    let now = now_ms();
    let resets_at = w
        .resets_at
        .filter(|&r| r > now)
        .or_else(|| stored_reset(core, &w.provider, &w.window, now));
    let prev = get(core, thread_id)?;
    let wait = LimitWait {
        thread_id,
        provider: w.provider.clone(),
        window: w.window.clone(),
        resets_at,
        until: resume_at(resets_at, now),
        since: prev.as_ref().map_or(now, |p| p.since),
        error: error.to_string(),
    };
    core.db.with(|c| {
        c.execute(
            "INSERT INTO limit_waits(thread_id, provider, window, resets_at, until, since, error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(thread_id) DO UPDATE SET provider = excluded.provider, window = excluded.window,
               resets_at = excluded.resets_at, until = excluded.until, error = excluded.error",
            params![
                thread_id,
                wait.provider,
                wait.window,
                wait.resets_at,
                wait.until,
                wait.since,
                wait.error
            ],
        )?;
        Ok(())
    })?;
    Ok((wait, prev.is_none()))
}

/// Ends the wait of `thread_id` (the request went through, or the turn was cancelled).
pub fn clear(core: &Core, thread_id: i64) -> anyhow::Result<()> {
    let n = core
        .db
        .with(|c| Ok(c.execute("DELETE FROM limit_waits WHERE thread_id = ?1", [thread_id])?))?;
    if n > 0 {
        core.emit(CoreEvent::LimitWait {
            thread_id,
            until: None,
            started: false,
        });
    }
    Ok(())
}

/// Drops waits whose turn is gone (no journal row: the thread is not resumed at start).
pub fn prune(core: &Core) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "DELETE FROM limit_waits WHERE thread_id NOT IN (SELECT thread_id FROM journal)",
            [],
        )?;
        Ok(())
    })
}

/// Sleeps until `w.until`; `started`: the wait has just begun (`enter`). False when cancelled first (the wait is
/// cleared then: a cancelled turn does not resume by itself).
pub(crate) async fn sleep(
    core: &Core,
    w: &LimitWait,
    started: bool,
    cancel: &CancellationToken,
) -> anyhow::Result<bool> {
    core.emit(CoreEvent::LimitWait {
        thread_id: w.thread_id,
        until: Some(w.until),
        started,
    });
    loop {
        let left = w.until - now_ms();
        if left <= 0 {
            return Ok(true);
        }
        let step = Duration::from_millis(left as u64);
        let step = if TICK.is_zero() { step } else { step.min(TICK) };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                clear(core, w.thread_id)?;
                return Ok(false);
            }
            _ = tokio::time::sleep(step) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_time() {
        // Test builds use no grace, no floor and a 50 ms retry.
        assert_eq!(resume_at(Some(5_000), 1_000), 5_000);
        assert_eq!(resume_at(Some(500), 1_000), 1_000 + RETRY_MS);
        assert_eq!(resume_at(None, 1_000), 1_000 + RETRY_MS);
    }
}
