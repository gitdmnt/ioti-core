//! OWNER: CoreBots. Cron routines: a prompt queued to a thread on schedule (design-crate-split 5.5), its result told
//! as `CoreEvent::RoutineEnded`. ponytail: the thread is a bot's default conversation and the app names a routine by
//! its bot (`Routine::bot_id`, `RoutineInput::bot_id`) until S8 keys the turns by thread.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::i18n::{self, Msg};
use crate::{Core, CoreEvent, bots, now_ms};

/// How long a routine waits for the bot's turn before reporting a timeout.
const RESULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Routine {
    pub id: i64,
    /// Where the prompt goes.
    pub thread_id: i64,
    /// The bot whose default conversation `thread_id` is (the app's).
    pub bot_id: i64,
    pub cron: String,
    pub prompt: String,
    pub enabled: bool,
    pub last_run_at: Option<i64>,
    /// What the last run reported (the notification body), so a run that never started is still visible in the app.
    pub last_result: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutineInput {
    /// The bot whose default conversation the prompt goes to.
    pub bot_id: i64,
    /// 5-field (`min hour dom mon dow`) or 6/7-field with seconds (local time).
    pub cron: String,
    pub prompt: String,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

fn enabled_default() -> bool {
    true
}

/// Parses a cron expression; 5-field expressions get a leading `0` seconds field.
pub fn schedule(expr: &str) -> anyhow::Result<cron::Schedule> {
    let expr = expr.trim();
    let full = if expr.split_whitespace().count() == 5 {
        format!("0 {expr}")
    } else {
        expr.to_string()
    };
    cron::Schedule::from_str(&full)
        .map_err(|e| anyhow::anyhow!("invalid cron expression `{expr}`: {e}"))
}

fn row(r: &Row) -> rusqlite::Result<Routine> {
    Ok(Routine {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        bot_id: r.get(2)?,
        cron: r.get(3)?,
        prompt: r.get(4)?,
        enabled: r.get(5)?,
        last_run_at: r.get(6)?,
        last_result: r.get(7)?,
    })
}

const SELECT: &str =
    "SELECT r.id, r.thread_id, COALESCE(b.id, 0), r.cron, r.prompt, r.enabled, r.last_run_at,
    r.last_result FROM routines r LEFT JOIN bots b ON b.thread_id = r.thread_id";

/// The default conversation of the input's bot.
fn thread_of(core: &Core, input: &RoutineInput) -> anyhow::Result<i64> {
    Ok(bots::get(core, input.bot_id)?.thread_id)
}

fn validate(input: &RoutineInput) -> anyhow::Result<()> {
    schedule(&input.cron)?;
    anyhow::ensure!(!input.prompt.trim().is_empty(), "routine prompt is empty");
    Ok(())
}

pub fn create(core: &Core, input: &RoutineInput) -> anyhow::Result<Routine> {
    validate(input)?;
    let thread_id = thread_of(core, input)?;
    let id = core.db.with(|c| {
        c.execute(
            "INSERT INTO routines(thread_id, cron, prompt, enabled) VALUES (?1, ?2, ?3, ?4)",
            params![thread_id, input.cron.trim(), input.prompt, input.enabled],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    get(core, id)
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Routine> {
    core.db
        .with(|c| {
            Ok(c.query_row(&format!("{SELECT} WHERE r.id = ?1"), [id], row)
                .optional()?)
        })?
        .ok_or_else(|| anyhow::anyhow!("routine {id} does not exist"))
}

pub fn list(core: &Core, bot_id: Option<i64>) -> anyhow::Result<Vec<Routine>> {
    core.db.with(|c| {
        let mut stmt = c.prepare(&format!(
            "{SELECT} WHERE ?1 IS NULL OR b.id = ?1 ORDER BY r.id"
        ))?;
        Ok(stmt
            .query_map([bot_id], row)?
            .collect::<rusqlite::Result<_>>()?)
    })
}

pub fn update(core: &Core, id: i64, input: &RoutineInput) -> anyhow::Result<Routine> {
    validate(input)?;
    let thread_id = thread_of(core, input)?;
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE routines SET thread_id = ?1, cron = ?2, prompt = ?3, enabled = ?4 WHERE id = ?5",
            params![thread_id, input.cron.trim(), input.prompt, input.enabled, id],
        )?)
    })?;
    anyhow::ensure!(n == 1, "routine {id} does not exist");
    get(core, id)
}

pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute("DELETE FROM routines WHERE id = ?1", [id])?;
        Ok(())
    })
}

/// Routines with an occurrence in (since, now].
pub fn due(
    core: &Core,
    since: DateTime<Local>,
    now: DateTime<Local>,
) -> anyhow::Result<Vec<Routine>> {
    Ok(list(core, None)?
        .into_iter()
        .filter(|r| r.enabled)
        .filter(|r| {
            schedule(&r.cron)
                .ok()
                .and_then(|s| s.after(&since).next())
                .is_some_and(|next| next <= now)
        })
        .collect())
}

/// Minute ticker. Occurrences missed while the app was closed are not replayed.
pub fn start(core: Arc<Core>) {
    core.clone().spawn(async move {
        let mut since = Local::now();
        loop {
            let secs_left = 60 - u64::from(chrono::Timelike::second(&Local::now()));
            tokio::time::sleep(Duration::from_secs(secs_left)).await;
            let now = Local::now();
            match due(&core, since, now) {
                Ok(routines) => {
                    for r in routines {
                        tokio::spawn(fire(core.clone(), r));
                    }
                }
                Err(e) => tracing::error!("routines: {e:#}"),
            }
            since = now;
        }
    });
}

/// Queues the prompt to the bot, waits for the turn and tells a short summary (`CoreEvent::RoutineEnded`).
pub async fn fire(core: Arc<Core>, r: Routine) {
    let _ = core.db.with(|c| {
        c.execute(
            "UPDATE routines SET last_run_at = ?1 WHERE id = ?2",
            params![now_ms(), r.id],
        )?;
        Ok(())
    });
    let (tx, rx) = oneshot::channel();
    let text = format!("Routine #{} (`{}`):\n{}", r.id, r.cron, r.prompt);
    let body = match bots::enqueue(&core, r.bot_id, text, Some(tx)) {
        Err(e) => Err(format!("{e:#}")),
        Ok(()) => Ok(tokio::time::timeout(RESULT_TIMEOUT, rx).await),
    };
    // The language is read after the wait, so a change during a long turn applies.
    let lang = i18n::lang(&core);
    let failed = !matches!(body, Ok(Ok(Ok(_))));
    let body = match body {
        Err(error) => Msg::RoutineCouldNotStart { error: &error }.text(lang),
        Ok(Ok(Ok(answer))) if !answer.trim().is_empty() => summarize(&answer),
        Ok(Ok(Ok(_))) => Msg::RoutineNoText.text(lang),
        Ok(Ok(Err(_))) => Msg::RoutineEndedEarly.text(lang),
        Ok(Err(_)) => Msg::RoutineStillRunning.text(lang),
    };
    let _ = core.db.with(|c| {
        c.execute(
            "UPDATE routines SET last_result = ?1 WHERE id = ?2",
            params![body, r.id],
        )?;
        Ok(())
    });
    core.emit(CoreEvent::RoutineEnded {
        routine_id: r.id,
        thread_id: r.thread_id,
        text: body,
        failed,
    });
}

/// First 3 non-empty lines, at most 300 chars.
fn summarize(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .collect();
    let s = lines.join("\n");
    if s.chars().count() > 300 {
        format!("{}…", s.chars().take(300).collect::<String>())
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::NotificationKind;
    use crate::agent::testutil;
    use crate::bots::BotInput;

    #[test]
    fn crud_and_due() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let bot = bots::create(
            &core,
            &BotInput {
                name: "A".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let input = RoutineInput {
            bot_id: bot.id,
            cron: "*/5 * * * *".into(),
            prompt: "check".into(),
            enabled: true,
        };
        let r = create(&core, &input).unwrap();
        assert!(
            create(
                &core,
                &RoutineInput {
                    cron: "every day".into(),
                    ..input.clone()
                }
            )
            .is_err()
        );

        let at = |h: u32, m: u32| {
            chrono::TimeZone::with_ymd_and_hms(&Local, 2026, 11, 25, h, m, 0).unwrap()
        };
        assert_eq!(due(&core, at(9, 0), at(9, 5)).unwrap().len(), 1);
        assert!(due(&core, at(9, 1), at(9, 4)).unwrap().is_empty());
        update(
            &core,
            r.id,
            &RoutineInput {
                enabled: false,
                ..input
            },
        )
        .unwrap();
        assert!(due(&core, at(9, 0), at(9, 5)).unwrap().is_empty());
        assert_eq!(list(&core, Some(bot.id)).unwrap().len(), 1);
        delete(&core, r.id).unwrap();
        assert!(list(&core, None).unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fire_notifies_with_summary() {
        let turns = vec![
            ScriptedLlm::text("All green.\n\nDetails follow."),
            ScriptedLlm::text(r#"{"ops":[]}"#),
        ];
        let (core, _llm, _dir) = testutil::core(turns, 200_000);
        let bot = bots::create(
            &core,
            &BotInput {
                name: "A".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let r = create(
            &core,
            &RoutineInput {
                bot_id: bot.id,
                cron: "0 9 * * *".into(),
                prompt: "status?".into(),
                enabled: true,
            },
        )
        .unwrap();
        let mut events = core.events.subscribe();
        fire(core.clone(), r.clone()).await;
        let n = loop {
            if let CoreEvent::Notification(n) = events.recv().await.unwrap() {
                break n;
            }
        };
        assert_eq!(n.kind, NotificationKind::RoutineResult);
        assert_eq!(n.body, "All green.\nDetails follow.");
        assert!(get(&core, r.id).unwrap().last_run_at.is_some());
    }
}
