//! OWNER: Core. One-time schedules (design-schedule): a prompt queued once to a conversation's thread at `run_at`, `after`
//! a duration or `at` a date and time (`when`). The timer (`start`, started by `routines::start`) fires a due one
//! as a system input without waiting for the answer, which reaches the user like any reply. A fired row stays until
//! the conversation has taken it (its mark `Schedule #<id> (` is in `events`, `taken`), so one lost from the
//! in-memory queue by a restart fires again (`reset_lost`). Changes go out as `CoreEvent::ScheduleChanged`.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, TimeDelta, TimeZone};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::{Core, CoreEvent, memory, now_ms};

/// Wakes the timer after a schedule was created or cancelled, so it sleeps until the new earliest one.
static WAKE: Notify = Notify::const_new();

/// The longest the timer sleeps: it sees the clock again after a sleep of the machine or a change of its time.
const MAX_SLEEP_MS: i64 = 60_000;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Schedule {
    pub id: i64,
    /// Where the prompt goes.
    pub thread_id: i64,
    /// The bot whose memory is the thread's own (`memory::own_bot`); 0 for none.
    pub bot_id: i64,
    /// When it fires (ms).
    pub run_at: i64,
    pub prompt: String,
    pub created_at: i64,
    /// When it was queued to the conversation; None while it waits.
    pub fired_at: Option<i64>,
}

fn row(r: &Row) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        bot_id: 0,
        run_at: r.get(2)?,
        prompt: r.get(3)?,
        created_at: r.get(4)?,
        fired_at: r.get(5)?,
    })
}

const SELECT: &str = "SELECT id, thread_id, run_at, prompt, created_at, fired_at FROM schedules";

/// `s` with the bot of its thread's own memory.
fn with_bot(core: &Core, mut s: Schedule) -> Schedule {
    s.bot_id = memory::own_bot(core, &crate::turns::turn_of(s.thread_id, None)).unwrap_or(0);
    s
}

fn changed(core: &Core, schedule_id: i64, thread_id: i64) {
    core.emit(CoreEvent::ScheduleChanged {
        schedule_id,
        thread_id,
    });
}

/// A schedule of the conversation on `thread_id`, firing at `run_at` (ms); it must be later than now and
/// `prompt` must not be empty.
pub fn create_in(
    core: &Core,
    thread_id: i64,
    run_at: i64,
    prompt: &str,
) -> anyhow::Result<Schedule> {
    anyhow::ensure!(!prompt.trim().is_empty(), "schedule prompt is empty");
    let now = now_ms();
    anyhow::ensure!(run_at > now, "the schedule's time is in the past");
    let id = core.db.with(|c| {
        c.execute(
            "INSERT INTO schedules(thread_id, run_at, prompt, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![thread_id, run_at, prompt, now],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    changed(core, id, thread_id);
    WAKE.notify_waiters();
    get(core, id)
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Schedule> {
    let s = core
        .db
        .with(|c| {
            Ok(c.query_row(&format!("{SELECT} WHERE id = ?1"), [id], row)
                .optional()?)
        })?
        .ok_or_else(|| anyhow::anyhow!("schedule {id} does not exist"))?;
    Ok(with_bot(core, s))
}

/// The schedules of the conversation on `thread_id`, by `run_at` then id; every schedule for None.
pub fn list_in(core: &Core, thread_id: Option<i64>) -> anyhow::Result<Vec<Schedule>> {
    let all: Vec<Schedule> = core.db.with(|c| {
        let mut stmt = c.prepare(&format!(
            "{SELECT} WHERE ?1 IS NULL OR thread_id = ?1 ORDER BY run_at, id"
        ))?;
        Ok(stmt
            .query_map([thread_id], row)?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    Ok(all.into_iter().map(|s| with_bot(core, s)).collect())
}

/// Deletes a schedule that has not fired and returns it. An error for one that has fired or does not exist.
pub fn cancel(core: &Core, id: i64) -> anyhow::Result<Schedule> {
    let s = get(core, id)?;
    let n = core.db.with(|c| {
        Ok(c.execute(
            "DELETE FROM schedules WHERE id = ?1 AND fired_at IS NULL",
            [id],
        )?)
    })?;
    anyhow::ensure!(n == 1, "schedule {id} has already fired");
    changed(core, s.id, s.thread_id);
    WAKE.notify_waiters();
    Ok(s)
}

/// The time `after` (a duration from `now`) or `at` (a date and time) names: exactly one of them, later than
/// `now`. `after` is number-unit pairs (`s`, `m`, `h`, `d`; `2h30m`, `2h 30m`); `at` is `YYYY-MM-DD HH:MM[:SS]`
/// in local time or RFC 3339 with an offset.
pub fn when(
    after: Option<&str>,
    at: Option<&str>,
    now: DateTime<Local>,
) -> anyhow::Result<DateTime<Local>> {
    let t = match (after, at) {
        (Some(after), None) => seconds(after)
            .and_then(TimeDelta::try_seconds)
            .and_then(|d| now.checked_add_signed(d))
            .ok_or_else(|| {
                anyhow::anyhow!("`after` must be like `90s`, `15m`, `2h30m` or `1d`.")
            })?,
        (None, Some(at)) => local_or_rfc3339(at.trim())?,
        _ => anyhow::bail!("Give exactly one of `after` and `at`."),
    };
    anyhow::ensure!(t > now, "`at` is in the past. Now {}.", stamp(now));
    Ok(t)
}

/// The seconds of a duration like `2h30m` (at least 1); None when it does not read.
fn seconds(s: &str) -> Option<i64> {
    let mut rest = s.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let n: i64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit = match rest.chars().next()? {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return None,
        };
        rest = &rest[1..];
        if rest.starts_with(|c: char| c.is_alphabetic()) {
            return None;
        }
        total = total.checked_add(n.checked_mul(unit)?)?;
        rest = rest.trim_start();
    }
    (total >= 1).then_some(total)
}

fn local_or_rfc3339(at: &str) -> anyhow::Result<DateTime<Local>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(at) {
        return Ok(t.with_timezone(&Local));
    }
    let naive = ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(at, f).ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "`at` must be like `2026-05-01 09:00` or `2026-05-01 09:00:30` (local time), or \
                 `2026-05-01T09:00:00+09:00`."
            )
        })?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .ok_or_else(|| anyhow::anyhow!("`at` {at} does not exist in local time."))
}

/// `2026-05-01 09:00:00 +09:00`: local time with its offset.
pub fn stamp(t: DateTime<Local>) -> String {
    t.format("%Y-%m-%d %H:%M:%S %:z").to_string()
}

/// `stamp` of `ms`.
pub fn stamp_ms(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map_or_else(|| ms.to_string(), stamp)
}

/// `40 s`, `15 min`, `2 h 5 min`, `3 d 4 h`: the largest two units of `ms` (0 and less: `0 s`).
pub fn span(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let parts = [
        (s / 86_400, "d"),
        (s / 3600 % 24, "h"),
        (s / 60 % 60, "min"),
        (s % 60, "s"),
    ];
    let Some(first) = parts.iter().position(|(n, _)| *n > 0) else {
        return "0 s".into();
    };
    (parts[first..].iter().take(2))
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n} {unit}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The system input a schedule fires with, at `now` (ms); it starts with the mark `taken` looks for.
fn text(s: &Schedule, now: i64) -> String {
    let late = now - s.run_at;
    let late = match late >= 60_000 {
        true => format!(", {} late", span(late)),
        false => String::new(),
    };
    format!(
        "Schedule #{} (set {} for {}, now {}{late}):\n{}",
        s.id,
        stamp_ms(s.created_at),
        stamp_ms(s.run_at),
        stamp_ms(now),
        s.prompt
    )
}

/// The waiting schedules due at `now` (ms), by `run_at` then id.
pub(crate) fn due(core: &Core, now: i64) -> anyhow::Result<Vec<Schedule>> {
    let all: Vec<Schedule> = core.db.with(|c| {
        let mut stmt = c.prepare(&format!(
            "{SELECT} WHERE fired_at IS NULL AND run_at <= ?1 ORDER BY run_at, id"
        ))?;
        Ok(stmt
            .query_map([now], row)?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    Ok(all)
}

/// Queues `s` to its conversation at `now` (ms) without waiting for the answer. Nothing for one cancelled in the
/// meantime; one the conversation could not take waits again, for the next round.
pub(crate) fn fire(core: &Arc<Core>, s: &Schedule, now: i64) {
    let marked = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE schedules SET fired_at = ?1 WHERE id = ?2 AND fired_at IS NULL",
            params![now, s.id],
        )?)
    });
    match marked {
        Ok(1) => {}
        Ok(_) => return,
        Err(e) => {
            tracing::error!("schedule #{}: {e:#}", s.id);
            return;
        }
    }
    if let Err(e) = crate::turns::enqueue(core, s.thread_id, text(s, now), None, 0) {
        tracing::error!("schedule #{}: could not queue its prompt: {e:#}", s.id);
        let _ = core.db.with(|c| {
            c.execute("UPDATE schedules SET fired_at = NULL WHERE id = ?1", [s.id])?;
            Ok(())
        });
        return;
    }
    changed(core, s.id, s.thread_id);
}

/// Deletes the fired schedules whose conversation has taken them (their mark is in its `events` since they
/// fired) and tells each.
pub(crate) fn taken(core: &Core) -> anyhow::Result<Vec<i64>> {
    let gone: Vec<(i64, i64)> = core.db.with(|c| {
        let mut stmt = c.prepare(
            "DELETE FROM schedules
            WHERE fired_at IS NOT NULL
              AND EXISTS (
                SELECT 1 FROM events e
                WHERE e.thread_id = schedules.thread_id
                  AND e.origin = 'system'
                  AND e.created_at >= schedules.fired_at
                  AND e.body LIKE '%Schedule #' || schedules.id || ' (%'
              )
            RETURNING id, thread_id",
        )?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    for &(id, thread_id) in &gone {
        changed(core, id, thread_id);
    }
    Ok(gone.into_iter().map(|(id, _)| id).collect())
}

/// Puts the fired schedules back to waiting: at start, after `taken`, they are the ones a restart lost from the
/// conversation's in-memory queue.
pub(crate) fn reset_lost(core: &Core) -> anyhow::Result<usize> {
    core.db.with(|c| {
        Ok(c.execute(
            "UPDATE schedules SET fired_at = NULL WHERE fired_at IS NOT NULL",
            [],
        )?)
    })
}

/// One round of the timer at `now` (ms): drops the taken, on the `first` round puts the lost back, fires the
/// due. Returns the earliest later `run_at` of a waiting schedule.
pub(crate) fn tick(core: &Arc<Core>, first: bool, now: i64) -> anyhow::Result<Option<i64>> {
    taken(core)?;
    if first {
        reset_lost(core)?;
    }
    for s in due(core, now)? {
        fire(core, &s, now);
    }
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT MIN(run_at) FROM schedules WHERE fired_at IS NULL AND run_at > ?1",
            [now],
            |r| r.get(0),
        )?)
    })
}

/// The timer: fires each schedule at its time, and on start the ones whose time passed while the app was closed
/// (their prompt says how late). `routines::start` calls it.
pub fn start(core: Arc<Core>) {
    core.clone().spawn(async move {
        let mut first = true;
        loop {
            // Registered before the round, so a schedule created during it wakes the sleep that follows.
            let wake = WAKE.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let now = now_ms();
            let next = tick(&core, first, now).unwrap_or_else(|e| {
                tracing::error!("schedules: {e:#}");
                None
            });
            first = false;
            let wait = next.map_or(MAX_SLEEP_MS, |t| (t - now_ms()).clamp(0, MAX_SLEEP_MS));
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                _ = wake => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use ioti_router::{Content, Message, ScriptedLlm};

    use super::*;
    use crate::agent::testutil;

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 5, 1, 8, 45, 0).unwrap()
    }

    #[test]
    fn when_reads_after_and_at() {
        let after = |s: &str| when(Some(s), None, now()).map(|t| (t - now()).num_seconds());
        assert_eq!(after("90s").unwrap(), 90);
        assert_eq!(after("15m").unwrap(), 900);
        assert_eq!(after("2h30m").unwrap(), 9000);
        assert_eq!(after(" 2h 30m ").unwrap(), 9000);
        assert_eq!(after("1d").unwrap(), 86_400);
        assert_eq!(after("1d2h3m4s").unwrap(), 93_784);
        for bad in [
            "15",
            "1.5h",
            "15min",
            "",
            "0s",
            "h",
            "m15",
            "99999999999999999d",
        ] {
            let e = after(bad).unwrap_err().to_string();
            assert!(e.starts_with("`after` must be like"), "{bad}: {e}");
        }

        let at = |s: &str| when(None, Some(s), now());
        let nine = Local.with_ymd_and_hms(2026, 5, 1, 9, 0, 0).unwrap();
        assert_eq!(at("2026-05-01 09:00").unwrap(), nine);
        assert_eq!(
            at("2026-05-01 09:00:30").unwrap(),
            nine + TimeDelta::seconds(30)
        );
        let rfc = at("2026-05-02T09:00:00+09:00").unwrap();
        assert_eq!(rfc.timestamp(), 1_777_680_000);
        let e = at("09:00").unwrap_err().to_string();
        assert!(e.starts_with("`at` must be like"), "{e}");
        let e = at("2026-05-01 08:00").unwrap_err().to_string();
        assert_eq!(e, format!("`at` is in the past. Now {}.", stamp(now())));
        assert!(stamp(now()).starts_with("2026-05-01 08:45:00 "));

        for (after, at) in [(None, None), (Some("1m"), Some("2026-05-01 09:00"))] {
            let e = when(after, at, now()).unwrap_err().to_string();
            assert_eq!(e, "Give exactly one of `after` and `at`.");
        }
    }

    #[test]
    fn span_shows_the_largest_two_units() {
        let s = 1000;
        assert_eq!(span(40 * s), "40 s");
        assert_eq!(span(15 * 60 * s), "15 min");
        assert_eq!(span((2 * 3600 + 5 * 60 + 9) * s), "2 h 5 min");
        assert_eq!(span((3 * 86_400 + 4 * 3600 + 7) * s), "3 d 4 h");
        assert_eq!(span((86_400 + 30) * s), "1 d");
        assert_eq!(span(-5), "0 s");
    }

    #[test]
    fn crud() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let t = testutil::conversation(&core);
        let later = now_ms() + 60_000;
        assert!(create_in(&core, t, later, "  ").is_err());
        assert!(create_in(&core, t, now_ms() - 1, "x").is_err());
        let b = create_in(&core, t, later + 1000, "second").unwrap();
        let a = create_in(&core, t, later, "first").unwrap();
        assert_eq!((a.thread_id, a.bot_id, a.fired_at), (t, 0, None));
        let ids: Vec<i64> = list_in(&core, Some(t))
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, [a.id, b.id]);
        assert!(list_in(&core, Some(t + 1)).unwrap().is_empty());
        assert_eq!(list_in(&core, None).unwrap().len(), 2);

        assert_eq!(cancel(&core, a.id).unwrap(), a);
        assert!(get(&core, a.id).is_err());
        assert!(
            cancel(&core, a.id)
                .unwrap_err()
                .to_string()
                .contains("does not exist")
        );
        core.db
            .with(|c| {
                c.execute("UPDATE schedules SET fired_at = 1 WHERE id = ?1", [b.id])?;
                Ok(())
            })
            .unwrap();
        let e = cancel(&core, b.id).unwrap_err().to_string();
        assert!(e.contains("already fired"), "{e}");
        assert!(get(&core, b.id).is_ok());
    }

    /// Writes the system input the conversation on `t` takes for schedule `id`, as a turn would.
    fn take(core: &Core, t: i64, id: i64) {
        let text = format!("<system-input>\nSchedule #{id} (set ...):\nx\n</system-input>");
        let msg = Message::User {
            content: vec![Content::Text { text }],
            timestamp: now_ms(),
        };
        crate::thread::append_input(core, t, &msg, "system").unwrap();
    }

    fn set_run_at(core: &Core, id: i64, run_at: i64) {
        core.db
            .with(|c| {
                c.execute(
                    "UPDATE schedules SET run_at = ?1 WHERE id = ?2",
                    [run_at, id],
                )?;
                Ok(())
            })
            .unwrap();
    }

    /// The turns of `n` fired schedules' conversations (an answer and the memory consolidation's).
    fn answers(n: usize) -> Vec<Vec<Content>> {
        (0..n)
            .flat_map(|_| {
                [
                    ScriptedLlm::text("Done."),
                    ScriptedLlm::text(r#"{"ops":[]}"#),
                ]
            })
            .collect()
    }

    /// Waits for a turn of the conversation on `t` to end.
    async fn turn_ended(events: &mut crate::events::Receiver, t: i64) {
        loop {
            if let CoreEvent::TurnEnded { thread_id, .. } = events.recv().await.unwrap()
                && thread_id == t
            {
                return;
            }
        }
    }

    /// Only due schedules fire; a fired one stays until its conversation's turn took it, and then goes.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_due_schedules_fire_and_go_once_taken() {
        let (core, _llm, _dir) = testutil::core_only(answers(1), 200_000);
        let t = testutil::conversation(&core);
        let now = now_ms();
        let due_one = create_in(&core, t, now + 60_000, "due").unwrap();
        let later = create_in(&core, t, now + 120_000, "later").unwrap();
        set_run_at(&core, due_one.id, now - 1);
        let mut events = core.events.subscribe();

        let next = tick(&core, false, now).unwrap();
        assert_eq!(next, Some(later.run_at));
        assert!(get(&core, due_one.id).unwrap().fired_at.is_some());
        assert!(get(&core, later.id).unwrap().fired_at.is_none());

        turn_ended(&mut events, t).await;
        assert_eq!(taken(&core).unwrap(), [due_one.id]);
        assert!(get(&core, due_one.id).is_err());
        assert!(get(&core, later.id).is_ok());
    }

    /// A fired schedule stays until its own mark is in its conversation: the mark of `#11` is not that of `#1`.
    #[test]
    fn a_fired_schedule_stays_until_its_mark_is_in() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let t = testutil::conversation(&core);
        let s = create_in(&core, t, now_ms() + 60_000, "x").unwrap();
        core.db
            .with(|c| {
                c.execute("UPDATE schedules SET fired_at = ?1", [now_ms()])?;
                Ok(())
            })
            .unwrap();
        take(&core, t, s.id * 10 + 1);
        take(&core, testutil::conversation(&core), s.id);
        assert!(taken(&core).unwrap().is_empty());
        take(&core, t, s.id);
        assert_eq!(taken(&core).unwrap(), [s.id]);
    }

    /// On the first round, a fired schedule without its mark fires again; one with it does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_round_fires_again_what_a_restart_lost() {
        let (core, _llm, _dir) = testutil::core_only(answers(1), 200_000);
        let t = testutil::conversation(&core);
        let now = now_ms();
        let lost = create_in(&core, t, now + 60_000, "lost").unwrap();
        let took = create_in(&core, t, now + 60_000, "took").unwrap();
        core.db
            .with(|c| {
                c.execute(
                    "UPDATE schedules SET run_at = ?1, fired_at = ?1",
                    [now - 10],
                )?;
                Ok(())
            })
            .unwrap();
        take(&core, t, took.id);

        assert_eq!(tick(&core, false, now).unwrap(), None);
        assert_eq!(get(&core, lost.id).unwrap().fired_at, Some(now - 10));
        let mut events = core.events.subscribe();
        assert_eq!(tick(&core, true, now).unwrap(), None);
        assert!(get(&core, took.id).is_err());
        assert_eq!(get(&core, lost.id).unwrap().fired_at, Some(now));
        turn_ended(&mut events, t).await;
    }

    #[test]
    fn a_late_fire_says_how_late() {
        let s = Schedule {
            id: 12,
            thread_id: 1,
            bot_id: 0,
            run_at: 1_000_000_000_000,
            prompt: "check the CI".into(),
            created_at: 1_000_000_000_000 - 900_000,
            fired_at: None,
        };
        let on_time = text(&s, s.run_at + 1000);
        assert!(on_time.starts_with("Schedule #12 (set "), "{on_time}");
        assert!(on_time.ends_with("):\ncheck the CI"), "{on_time}");
        assert!(!on_time.contains("late"), "{on_time}");
        let late = text(&s, s.run_at + (6 * 60 + 12) * 60_000);
        assert!(
            late.ends_with(", 6 h 12 min late):\ncheck the CI"),
            "{late}"
        );
    }
}
