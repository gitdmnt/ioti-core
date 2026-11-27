//! Whether a finished task turn goes to the skill review (design-skills 6.2 and 6.3, SK-R1). Numbers only: no
//! model is called. `judge` runs once per turn, right after the report and before the integration (7.7): it counts
//! the 6.2 signals, writes the report's `skill_feedback` into the table of that name, and applies the 6.3
//! conditions to the report's `learned` and verdicts. `record_turn` keeps, per ended turn, what no other table
//! does (the turn itself, a failure, trouble while integrating) and what the judgement said. The review itself is
//! `skills_review`.

use serde::{Deserialize, Serialize};

use super::*;
use crate::reports::{self, Body};
use crate::tasks::Task;

/// Setting: the 6.2 thresholds (JSON object, any field may be left out). Unset = `Thresholds::default`.
pub const THRESHOLDS_KEY: &str = "skill_review_thresholds";

/// A signal hits at or over its threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    /// Tool calls in the task's thread (about the top 30 % of real tasks).
    pub tool_calls: i64,
    /// Tool calls that failed (about the top 10 %).
    pub tool_errors: i64,
    /// Compactions of the task's thread.
    pub compactions: i64,
    /// Turns the task has run (the first one included).
    pub turns: i64,
    /// Earlier turns whose integration hit a conflict or a failed pre_merge hook.
    pub merge_trouble: i64,
    /// Messages the user sent the task directly (answers to its report cards left out).
    pub user_messages: i64,
    /// A task reviewed before goes again only with this many more tool calls since.
    pub again_after: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            tool_calls: 80,
            tool_errors: 8,
            compactions: 1,
            turns: 3,
            merge_trouble: 1,
            user_messages: 1,
            again_after: 40,
        }
    }
}

pub fn thresholds(core: &Core) -> Thresholds {
    core.db
        .setting::<Thresholds>(THRESHOLDS_KEY)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// The 6.2 numbers of a task, the turn being judged included.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Signals {
    pub tool_calls: i64,
    pub tool_errors: i64,
    pub compactions: i64,
    pub turns: i64,
    pub merge_trouble: i64,
    pub user_messages: i64,
    /// An earlier turn failed and this one is done.
    pub recovered: bool,
    /// Reads of skills (`skill`) in the task's thread.
    pub skills_read: i64,
}

impl Signals {
    /// The names of the signals that hit (6.2): the task was hard when there is any.
    pub fn hits(&self, t: &Thresholds) -> Vec<&'static str> {
        [
            ("tool_calls", self.tool_calls >= t.tool_calls),
            ("tool_errors", self.tool_errors >= t.tool_errors),
            ("compactions", self.compactions >= t.compactions),
            ("turns", self.turns >= t.turns),
            ("merge_trouble", self.merge_trouble >= t.merge_trouble),
            ("user_messages", self.user_messages >= t.user_messages),
            ("recovered", self.recovered),
        ]
        .into_iter()
        .filter_map(|(name, hit)| hit.then_some(name))
        .collect()
    }
}

/// What `judge` found for one turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Judgement {
    pub signals: Signals,
    /// `Signals::hits`; empty = not hard.
    pub hard: Vec<&'static str>,
    /// The 6.3 conditions (and the once-per-task rule of 6.2) send the task to review.
    pub review: bool,
}

/// The 6.3 conditions. `bad_verdicts`: skills the report called wrong or outdated.
pub fn wants_review(hard: bool, learned: usize, bad_verdicts: usize, read_skills: bool) -> bool {
    (hard && learned > 0) || (!hard && learned >= 2) || bad_verdicts > 0 || (hard && read_skills)
}

/// Counts the 6.2 signals of `task` for a turn that has just ended done (`task_turns` holds the earlier turns).
fn signals(conn: &Connection, task: &Task) -> anyhow::Result<Signals> {
    let (tool_calls, tool_errors): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(is_error != 0), 0) FROM tool_calls WHERE thread_id = ?1",
        [task.thread_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let compactions: i64 = conn.query_row(
        "SELECT COALESCE(MAX(epoch), 0) FROM requests WHERE thread_id = ?1",
        [task.thread_id],
        |r| r.get(0),
    )?;
    let (earlier, merge_trouble, failed): (i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(merge_trouble != 0), 0), COALESCE(SUM(status = 'failed'), 0)
         FROM task_turns WHERE task_id = ?1",
        [task.id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // The body is the message JSON; the answers' lead is plain words, so it appears in it as written.
    let user_messages: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events WHERE thread_id = ?1 AND kind = 'message' AND origin = 'human'
           AND instr(body, ?2) = 0",
        params![task.thread_id, reports::ANSWER_LEAD],
        |r| r.get(0),
    )?;
    let skills_read: i64 = conn.query_row(
        "SELECT COUNT(*) FROM skill_reads WHERE thread_id = ?1",
        [task.thread_id],
        |r| r.get(0),
    )?;
    Ok(Signals {
        tool_calls,
        tool_errors,
        compactions,
        turns: earlier + 1,
        merge_trouble,
        user_messages,
        recovered: failed > 0,
        skills_read,
    })
}

/// Writes the report's `skill_feedback` for the skills the task sees (the strongest of each name, 4.2) and
/// returns how many of them it called wrong or outdated. Names it does not see are dropped.
fn record_feedback(
    conn: &Connection,
    task: &Task,
    feedback: &[reports::SkillFeedback],
) -> anyhow::Result<usize> {
    if feedback.is_empty() {
        return Ok(0);
    }
    let all = list(conn)?;
    let view = View {
        bot: Some(task.bot_id),
        project: task.project_id,
        ..Default::default()
    };
    let seen = resolve(&all, view);
    let now = now_ms();
    let mut bad = 0;
    for f in feedback {
        let Some(r) = seen
            .iter()
            .find(|r| r.skill.name == f.name && r.shadowed_by.is_none())
        else {
            continue;
        };
        conn.execute(
            "INSERT INTO skill_feedback (ts, skill_id, task_id, verdict, note) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![now, r.skill.id, task.id, f.verdict.as_str(), f.note],
        )?;
        bad += usize::from(f.verdict.needs_fix());
    }
    Ok(bad)
}

/// Judges a turn that has just ended done, its report filed (or not: then nothing was learned or rated). None for
/// a `smol` task, which is never reviewed (6.2: light work). Writes the report's `skill_feedback`.
pub fn judge(core: &Core, task: &Task, report: Option<&Body>) -> anyhow::Result<Option<Judgement>> {
    if task.role.as_deref() == Some("smol") {
        return Ok(None);
    }
    let t = thresholds(core);
    let (learned, feedback) =
        report.map_or((0, &[][..]), |b| (b.learned.len(), &b.skill_feedback[..]));
    core.db.with(|c| {
        let signals = signals(c, task)?;
        let bad = record_feedback(c, task, feedback)?;
        let hard = signals.hits(&t);
        let mut review = wants_review(!hard.is_empty(), learned, bad, signals.skills_read > 0);
        // Once per task (6.2): a task reviewed before goes again only after enough new work. `skill_reviews`
        // holds the reviews that got past the cost gate, so one the gate stopped does not count.
        let last: Option<i64> = c
            .query_row(
                "SELECT tool_calls FROM skill_reviews WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
                [task.id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(n) = last {
            review &= signals.tool_calls - n >= t.again_after;
        }
        Ok(Some(Judgement {
            signals,
            hard,
            review,
        }))
    })
}

/// Records an ended turn (`done` or `failed`): `merge_trouble` = its integration hit a conflict or a failed
/// pre_merge hook; `judged` = what `judge` said of it, if it was judged.
pub fn record_turn(
    core: &Core,
    task: &Task,
    status: &str,
    merge_trouble: bool,
    judged: Option<&Judgement>,
) -> anyhow::Result<()> {
    core.db.with(|c| {
        let tool_calls: i64 = match judged {
            Some(j) => j.signals.tool_calls,
            None => c.query_row(
                "SELECT COUNT(*) FROM tool_calls WHERE thread_id = ?1",
                [task.thread_id],
                |r| r.get(0),
            )?,
        };
        c.execute(
            "INSERT INTO task_turns (ts, task_id, status, merge_trouble, tool_calls, hard, review)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                now_ms(),
                task.id,
                status,
                merge_trouble,
                tool_calls,
                judged.map(|j| j.hard.join(",")),
                judged.map(|j| j.review),
            ],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_6_3_conditions() {
        // (hard, learned, wrong or outdated verdicts, read a skill) → review
        let cases = [
            ((true, 1, 0, false), true),
            ((true, 0, 0, false), false),
            ((false, 1, 0, true), false),
            ((false, 2, 0, false), true),
            ((false, 0, 1, false), true),
            ((true, 0, 0, true), true),
        ];
        for ((hard, learned, bad, read), want) in cases {
            assert_eq!(
                wants_review(hard, learned, bad, read),
                want,
                "{hard} {learned} {bad} {read}"
            );
        }
    }

    #[test]
    fn signals_hit_at_their_threshold() {
        let t = Thresholds::default();
        let quiet = Signals {
            tool_calls: 79,
            tool_errors: 7,
            turns: 2,
            ..Default::default()
        };
        assert!(quiet.hits(&t).is_empty());
        let busy = Signals {
            tool_calls: 80,
            compactions: 1,
            recovered: true,
            ..quiet
        };
        assert_eq!(busy.hits(&t), ["tool_calls", "compactions", "recovered"]);
        // A partial setting keeps the other defaults.
        let t: Thresholds = serde_json::from_str(r#"{"tool_calls": 200}"#).unwrap();
        assert_eq!((t.tool_calls, t.tool_errors), (200, 8));
    }
}
