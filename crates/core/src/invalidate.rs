//! OWNER: CoreBots. M10 P3: an LLM judges the free-text `invalidate_note` of memories against the latest
//! turn and recently finished tasks and issues. A memory whose condition came true is marked stale
//! (needs review) or demoted to `search`. Nothing is deleted.
//!
//! Cheap by design: one call per bot per `memory_invalidate_interval` minutes (default 60, 0 = off),
//! at most `BATCH` memories per call, least recently checked first.

use router::{Context, Message, Model, SystemBlock};
use rusqlite::params;
use serde::Deserialize;

use crate::agent::{self, Attribution};
use crate::memory::{self, Memory};
use crate::{Core, now_ms, stats, thread};

pub const INTERVAL_KEY: &str = "memory_invalidate_interval";
const DEFAULT_INTERVAL_MIN: i64 = 60;
/// Memories judged per call.
pub const BATCH: usize = 20;
/// How far back finished tasks and issues are listed on the first check.
const FIRST_LOOKBACK_MS: i64 = 7 * 86_400_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub checked: usize,
    pub staled: usize,
    pub demoted: usize,
}

#[derive(Deserialize)]
struct Verdicts {
    #[serde(default)]
    invalid: Vec<Verdict>,
}

#[derive(Deserialize)]
struct Verdict {
    id: i64,
    #[serde(default)]
    action: Option<String>,
}

const PROMPT: &str = "You check whether stored memories of a persistent assistant are still true. \
Each memory below has a condition (\"invalid when\") under which it stops being true. \
Using ONLY the recent events and the latest turn, decide which conditions have clearly come true. \
Reply with ONLY a JSON object: {\"invalid\": [{\"id\": 12, \"action\": \"stale\"}, {\"id\": 9, \"action\": \"demote\"}]}\n\
action stale = the memory needs a review (it may be partly true or need rewriting); \
action demote = the memory is plainly obsolete and should leave the prompt (it stays searchable). \
Be conservative: when the evidence is missing or ambiguous, leave the memory out. \
Reply {\"invalid\": []} when no condition came true.";

fn interval_ms(core: &Core) -> i64 {
    core.db
        .setting::<i64>(INTERVAL_KEY)
        .ok()
        .flatten()
        .unwrap_or(DEFAULT_INTERVAL_MIN)
        .max(0)
        * 60_000
}

/// `?1` = bot id: the bot's own memories and those of the projects it leads.
const OWNED: &str = "(bot_id = ?1 OR project_id IN (SELECT id FROM projects WHERE bot_id = ?1))";

/// Last check of any memory of the bot, i.e. the last run (the rate limit).
fn last_run(core: &Core, bot_id: i64) -> anyhow::Result<Option<i64>> {
    core.db.with(|c| {
        Ok(c.query_row(
            &format!("SELECT MAX(invalidate_checked_at) FROM memories WHERE {OWNED}"),
            [bot_id],
            |r| r.get(0),
        )?)
    })
}

/// Memories with a note that are still in the prompt and not already flagged, least recently checked first.
pub fn candidates(core: &Core, bot_id: i64, limit: usize) -> anyhow::Result<Vec<Memory>> {
    let ids: Vec<i64> = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT id FROM memories WHERE {OWNED} AND invalidate_note != '' AND stale = 0 AND visibility != 'search'
             ORDER BY invalidate_checked_at IS NOT NULL, invalidate_checked_at, id LIMIT ?2"
        ))?;
        let rows = st.query_map(params![bot_id, limit as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    ids.into_iter().map(|id| memory::get(core, id)).collect()
}

/// Tasks of the bot and issues of its led projects that finished at or after `since`.
fn recent_events(core: &Core, bot_id: i64, since: i64) -> anyhow::Result<String> {
    core.db.with(|c| {
        let mut out = String::new();
        let mut st = c.prepare(
            "SELECT id, title, status FROM tasks WHERE bot_id = ?1 AND finished_at >= ?2 ORDER BY finished_at LIMIT 50",
        )?;
        for r in st.query_map(params![bot_id, since], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, title, status) = r?;
            out.push_str(&format!("- task #{id} \"{title}\": {status}\n"));
        }
        let mut st = c.prepare(
            "SELECT i.id, i.title, i.state, p.name FROM issues i JOIN projects p ON p.id = i.project_id
             WHERE p.bot_id = ?1 AND i.finished_at >= ?2 ORDER BY i.finished_at LIMIT 50",
        )?;
        for r in st.query_map(params![bot_id, since], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })? {
            let (id, title, state, project) = r?;
            out.push_str(&format!(
                "- issue #{id} \"{title}\" ({project}): {state}\n"
            ));
        }
        Ok(out)
    })
}

fn parse(reply: &str) -> anyhow::Result<Vec<Verdict>> {
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        anyhow::bail!("invalidate reply has no JSON object");
    };
    anyhow::ensure!(start < end, "invalidate reply has no JSON object");
    Ok(serde_json::from_str::<Verdicts>(&reply[start..=end])?.invalid)
}

/// Judges up to `BATCH` notes of the bot when the interval has passed (`force` skips the interval and the
/// off switch). Candidates are marked checked before the call, so a failing provider is not retried every turn.
pub async fn check(
    core: &Core,
    bot_id: i64,
    model: &Model,
    effort: Option<router::Effort>,
    turn: &[Message],
    force: bool,
) -> anyhow::Result<Report> {
    let interval = interval_ms(core);
    if interval == 0 && !force {
        return Ok(Report::default());
    }
    let now = now_ms();
    let last = last_run(core, bot_id)?;
    if !force && last.is_some_and(|t| now - t < interval) {
        return Ok(Report::default());
    }
    let items = candidates(core, bot_id, BATCH)?;
    if items.is_empty() {
        return Ok(Report::default());
    }
    core.db.with(|c| {
        let tx = c.transaction()?;
        for m in &items {
            tx.execute(
                "UPDATE memories SET invalidate_checked_at = ?2 WHERE id = ?1",
                params![m.id, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    })?;

    let mut prompt = String::from("# Memories\n\n");
    for m in &items {
        prompt.push_str(&format!(
            "- #{} ({}) {}\n  invalid when: {}\n",
            m.id,
            m.visibility,
            m.text.replace('\n', " "),
            m.invalidate_note.replace('\n', " ")
        ));
    }
    let events = recent_events(core, bot_id, last.unwrap_or(now - FIRST_LOOKBACK_MS))?;
    prompt.push_str("\n# Recently finished tasks and issues\n\n");
    prompt.push_str(if events.is_empty() {
        "(none)\n"
    } else {
        &events
    });
    prompt.push_str("\n# Latest turn\n\n");
    prompt.push_str(&memory::transcript(turn, 8_000));

    let ctx = Context {
        system: vec![SystemBlock {
            text: PROMPT.into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![router::Content::Text { text: prompt }],
            timestamp: now,
        }],
        tools: vec![],
    };
    let opts = crate::roles::background_opts(500, effort);
    let attribution = Attribution {
        thread_kind: "memory".into(),
        bot_id: Some(bot_id),
        ..Default::default()
    };
    let reply = agent::complete(
        core,
        core.llm.as_ref(),
        None,
        model,
        &ctx,
        &opts,
        &attribution,
    )
    .await?;
    let verdicts = parse(&thread::visible_text(&reply))?;

    let mut report = Report {
        checked: items.len(),
        ..Default::default()
    };
    for v in verdicts {
        let Some(m) = items.iter().find(|m| m.id == v.id) else {
            tracing::debug!("invalidate verdict for unshown memory {} dropped", v.id);
            continue;
        };
        let demote = v.action.as_deref() == Some("demote");
        let sql = if demote {
            "UPDATE memories SET visibility = 'search', updated_at = ?2 WHERE id = ?1"
        } else {
            "UPDATE memories SET stale = 1, updated_at = ?2 WHERE id = ?1"
        };
        core.db.with(|c| {
            c.execute(sql, params![m.id, now_ms()])?;
            Ok(())
        })?;
        if demote {
            report.demoted += 1;
        } else {
            report.staled += 1;
        }
        let op = if demote {
            "invalidate_demote"
        } else {
            "invalidate_stale"
        };
        if let Err(e) = stats::record_memory_op(core, Some(bot_id), op, Some(&m.visibility), 1) {
            tracing::warn!("record_memory_op failed: {e:#}");
        }
    }
    Ok(report)
}

/// `check` after an update pass, logging instead of failing.
pub async fn check_logged(
    core: &Core,
    bot_id: i64,
    model: &Model,
    effort: Option<router::Effort>,
    turn: &[Message],
) {
    match check(core, bot_id, model, effort, turn, false).await {
        Ok(r) if r.staled + r.demoted > 0 => {
            tracing::info!("bot {bot_id} invalidate_note check: {r:?}")
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("bot {bot_id} invalidate_note check failed: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil;
    use crate::bots::{self, BotInput};
    use crate::memory::{NewMemory, Scope};

    fn bot(core: &Core) -> i64 {
        bots::create(
            core,
            &BotInput {
                name: "B".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id
    }

    fn noted(core: &Core, b: i64, visibility: &str, text: &str, note: &str) -> i64 {
        memory::add(
            core,
            Scope::Bot(b),
            &NewMemory {
                invalidate_note: Some(note.into()),
                ..NewMemory::new(visibility, text, "user")
            },
        )
        .unwrap()
    }

    fn turn(text: &str) -> Vec<Message> {
        vec![Message::User {
            content: vec![router::Content::Text { text: text.into() }],
            timestamp: 0,
        }]
    }

    #[tokio::test]
    async fn judges_notes_marks_stale_or_demotes_and_rate_limits() {
        // Fresh DB ids are deterministic: 1..=6 in insertion order.
        let first = r#"{"invalid":[{"id":1,"action":"stale"},{"id":2,"action":"demote"},{"id":6,"action":"demote"}]}"#;
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text(first),
                ScriptedLlm::text(r#"{"invalid":[]}"#),
            ],
            200_000,
        );
        let (b, other) = (bot(&core), bot(&core));
        let a = noted(
            &core,
            b,
            "pinned",
            "Working on the login page",
            "the login page ships",
        );
        let d = noted(&core, b, "indexed", "Staying in Kyoto", "the trip is over");
        let keep = noted(&core, b, "pinned", "Uses Rust", "they switch languages");
        let plain = memory::add(
            &core,
            Scope::Bot(b),
            &NewMemory::new("pinned", "No note", "user"),
        )
        .unwrap();
        let searched = noted(&core, b, "search", "Old", "anything");
        let foreign = noted(&core, other, "pinned", "Other bot", "never");
        assert_eq!((a, d, keep, plain, searched, foreign), (1, 2, 3, 4, 5, 6));

        let model = testutil::model(200_000);
        let t = turn("The login page shipped, and I'm back from Kyoto");
        let r = check(&core, b, &model, None, &t, false).await.unwrap();
        assert_eq!(
            r,
            Report {
                checked: 3,
                staled: 1,
                demoted: 1
            }
        );
        let prompt = thread::visible_text(&llm.seen.lock().unwrap()[0].messages[0]);
        assert!(
            prompt.contains("invalid when: the login page ships"),
            "{prompt}"
        );
        assert!(!prompt.contains("#4 ") && !prompt.contains("#5 ") && !prompt.contains("#6 "));
        assert!(memory::get(&core, a).unwrap().stale);
        assert_eq!(memory::get(&core, d).unwrap().visibility, "search");
        let k = memory::get(&core, keep).unwrap();
        assert!(!k.stale && k.visibility == "pinned");
        assert_eq!(memory::get(&core, foreign).unwrap().visibility, "pinned");

        // Within the interval: no call.
        let r = check(&core, b, &model, None, &turn("again"), false)
            .await
            .unwrap();
        assert_eq!(r, Report::default());
        assert_eq!(llm.seen.lock().unwrap().len(), 1);

        // Forced: only the unflagged one is left.
        let r = check(&core, b, &model, None, &turn("again"), true)
            .await
            .unwrap();
        assert_eq!(r.checked, 1);

        // Off.
        core.db.set_setting(INTERVAL_KEY, &0).unwrap();
        noted(&core, b, "pinned", "New", "x");
        let r = check(&core, b, &model, None, &turn("x"), false)
            .await
            .unwrap();
        assert_eq!(r, Report::default());
        assert_eq!(llm.seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn no_candidates_no_call() {
        let (core, llm, _dir) = testutil::core(vec![], 200_000);
        let b = bot(&core);
        memory::add(
            &core,
            Scope::Bot(b),
            &NewMemory::new("pinned", "No note", "user"),
        )
        .unwrap();
        let r = check(&core, b, &testutil::model(200_000), None, &turn("hi"), true)
            .await
            .unwrap();
        assert_eq!(r, Report::default());
        assert!(llm.seen.lock().unwrap().is_empty());
    }
}
