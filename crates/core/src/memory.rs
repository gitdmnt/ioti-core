//! OWNER: CoreBots. Layered memory: profile (always in prompt), log (dated), note (expires), archive (search only).

use std::collections::HashSet;

use router::{Context, Message, Model, StreamOptions, SystemBlock};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};

use crate::agent::{self, Attribution};
use crate::{Core, now_ms, stats, thread};

pub const LAYERS: [&str; 4] = ["profile", "log", "note", "archive"];
pub const PROFILE_MAX_FACTS: usize = 100;
pub const PROFILE_MAX_CHARS: usize = 4_000;
const NOTE_TTL_MS: i64 = 7 * 24 * 3600 * 1000;
/// Log items shown in the prompt and to the update pass.
const LOG_LIMIT: usize = 30;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Scope {
    Bot(i64),
    Project(i64),
}

impl Scope {
    fn ids(self) -> (Option<i64>, Option<i64>) {
        match self {
            Scope::Bot(id) => (Some(id), None),
            Scope::Project(id) => (None, Some(id)),
        }
    }

    fn bot_id(self) -> Option<i64> {
        self.ids().0
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Memory {
    pub id: i64,
    pub bot_id: Option<i64>,
    pub project_id: Option<i64>,
    pub layer: String,
    pub text: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
}

const COLS: &str =
    "m.id, m.bot_id, m.project_id, m.layer, m.text, m.created_at, m.updated_at, m.expires_at";
/// `?1` = bot_id, `?2` = project_id, `?3` = now.
const SCOPE_LIVE: &str = "((?1 IS NOT NULL AND m.bot_id = ?1) OR (?2 IS NOT NULL AND m.project_id = ?2)) AND (m.expires_at IS NULL OR m.expires_at > ?3)";

fn row(r: &Row) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        project_id: r.get(2)?,
        layer: r.get(3)?,
        text: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        expires_at: r.get(7)?,
    })
}

fn check_layer(layer: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        LAYERS.contains(&layer),
        "unknown memory layer `{layer}`; use one of: {}",
        LAYERS.join(", ")
    );
    Ok(())
}

/// Adds a memory. Notes without `expires_at` expire after 7 days. Profile adds fail when the cap is reached.
pub fn add(
    core: &Core,
    scope: Scope,
    layer: &str,
    text: &str,
    expires_at: Option<i64>,
) -> anyhow::Result<i64> {
    check_layer(layer)?;
    let text = text.trim();
    anyhow::ensure!(
        !text.is_empty(),
        "memory text is empty; provide the fact to store"
    );
    let now = now_ms();
    let expires_at = expires_at.or((layer == "note").then_some(now + NOTE_TTL_MS));
    let (bot_id, project_id) = scope.ids();
    core.db.with(|c| {
        if layer == "profile" {
            check_profile_cap(c, bot_id, project_id, None, text)?;
        }
        c.execute(
            "INSERT INTO memories(bot_id, project_id, layer, text, created_at, updated_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![bot_id, project_id, layer, text, now, expires_at],
        )?;
        Ok(c.last_insert_rowid())
    })
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Memory> {
    core.db.with(|c| {
        c.query_row(
            &format!("SELECT {COLS} FROM memories m WHERE m.id = ?1"),
            [id],
            row,
        )
        .map_err(|_| anyhow::anyhow!("memory {id} does not exist"))
    })
}

pub fn update(core: &Core, id: i64, text: &str) -> anyhow::Result<()> {
    let text = text.trim();
    anyhow::ensure!(
        !text.is_empty(),
        "memory text is empty; delete the memory instead"
    );
    let m = get(core, id)?;
    core.db.with(|c| {
        if m.layer == "profile" {
            check_profile_cap(c, m.bot_id, m.project_id, Some(id), text)?;
        }
        c.execute(
            "UPDATE memories SET text = ?1, updated_at = ?2 WHERE id = ?3",
            params![text, now_ms(), id],
        )?;
        Ok(())
    })
}

pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute("DELETE FROM memories WHERE id = ?1", [id])?;
        Ok(())
    })
}

fn check_profile_cap(
    c: &Connection,
    bot_id: Option<i64>,
    project_id: Option<i64>,
    replacing: Option<i64>,
    text: &str,
) -> anyhow::Result<()> {
    let (n, chars): (i64, i64) = c.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(text)), 0) FROM memories m
         WHERE m.layer = 'profile' AND ((?1 IS NOT NULL AND m.bot_id = ?1) OR (?2 IS NOT NULL AND m.project_id = ?2)) AND m.id IS NOT ?3",
        params![bot_id, project_id, replacing],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if n as usize + 1 > PROFILE_MAX_FACTS
        || chars as usize + text.chars().count() > PROFILE_MAX_CHARS
    {
        anyhow::bail!(
            "profile is full ({PROFILE_MAX_FACTS} facts / {PROFILE_MAX_CHARS} chars). Replace or remove an outdated profile fact, \
             or store this in the `log` or `archive` layer instead"
        );
    }
    Ok(())
}

/// Live (unexpired) memories of a scope, oldest first.
pub fn list(core: &Core, scope: Scope, layer: Option<&str>) -> anyhow::Result<Vec<Memory>> {
    let (bot_id, project_id) = scope.ids();
    core.db.with(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT {COLS} FROM memories m WHERE {SCOPE_LIVE} AND (?4 IS NULL OR m.layer = ?4) ORDER BY m.created_at, m.id"
        ))?;
        let rows = stmt.query_map(params![bot_id, project_id, now_ms(), layer], row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// FTS5 search (bm25 order); falls back to substring match (CJK text has no word breaks for FTS).
pub fn search(
    core: &Core,
    scope: Scope,
    query: &str,
    layer: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<Memory>> {
    let (bot_id, project_id) = scope.ids();
    let fts = fts_query(query);
    let found = core.db.with(|c| {
        let mut out: Vec<Memory> = Vec::new();
        if !fts.is_empty() {
            let mut stmt = c.prepare(&format!(
                "SELECT {COLS} FROM memories_fts f JOIN memories m ON m.id = f.rowid
                 WHERE memories_fts MATCH ?5 AND {SCOPE_LIVE} AND (?4 IS NULL OR m.layer = ?4)
                 ORDER BY bm25(memories_fts) LIMIT ?6"
            ))?;
            let rows = stmt.query_map(params![bot_id, project_id, now_ms(), layer, fts, limit as i64], row)?;
            out = rows.collect::<rusqlite::Result<_>>()?;
        }
        if out.is_empty() && !query.trim().is_empty() {
            let mut stmt = c.prepare(&format!(
                "SELECT {COLS} FROM memories m WHERE instr(lower(m.text), lower(?5)) > 0 AND {SCOPE_LIVE} AND (?4 IS NULL OR m.layer = ?4)
                 ORDER BY m.updated_at DESC LIMIT ?6"
            ))?;
            let rows = stmt.query_map(params![bot_id, project_id, now_ms(), layer, query.trim(), limit as i64], row)?;
            out = rows.collect::<rusqlite::Result<_>>()?;
        }
        Ok(out)
    })?;
    let op = if found.is_empty() {
        "search_miss"
    } else {
        "search_hit"
    };
    if let Err(e) = stats::record_memory_op(core, scope.bot_id(), op, layer, 1) {
        tracing::warn!("record_memory_op failed: {e:#}");
    }
    Ok(found)
}

/// `"a" OR "b"` from the query's words; empty when there are none.
fn fts_query(q: &str) -> String {
    let words: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(32)
        .map(|w| format!("\"{w}\""))
        .collect();
    words.join(" OR ")
}

/// Log items for the prompt: FTS matches for `query` first, then the most recent, up to `limit`; oldest first.
pub fn relevant_log(
    core: &Core,
    scope: Scope,
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<Memory>> {
    let (bot_id, project_id) = scope.ids();
    let fts = fts_query(query);
    let mut items: Vec<Memory> = core.db.with(|c| {
        let mut out: Vec<Memory> = Vec::new();
        if !fts.is_empty() {
            let mut stmt = c.prepare(&format!(
                "SELECT {COLS} FROM memories_fts f JOIN memories m ON m.id = f.rowid
                 WHERE memories_fts MATCH ?4 AND m.layer = 'log' AND {SCOPE_LIVE} ORDER BY bm25(memories_fts) LIMIT ?5"
            ))?;
            out = stmt.query_map(params![bot_id, project_id, now_ms(), fts, limit as i64], row)?.collect::<rusqlite::Result<_>>()?;
        }
        let mut stmt =
            c.prepare(&format!("SELECT {COLS} FROM memories m WHERE m.layer = 'log' AND {SCOPE_LIVE} ORDER BY m.created_at DESC, m.id DESC LIMIT ?4"))?;
        for m in stmt.query_map(params![bot_id, project_id, now_ms(), limit as i64], row)? {
            let m = m?;
            if out.len() < limit && !out.iter().any(|o| o.id == m.id) {
                out.push(m);
            }
        }
        Ok(out)
    })?;
    items.sort_by_key(|m| (m.created_at, m.id));
    Ok(items)
}

/// Profile facts within the cap, one `- (#id) text` line each.
pub fn profile_text(core: &Core, scope: Scope) -> anyhow::Result<String> {
    let mut out = String::new();
    let mut chars = 0;
    for (i, m) in list(core, scope, Some("profile"))?.iter().enumerate() {
        chars += m.text.chars().count();
        if i >= PROFILE_MAX_FACTS || chars > PROFILE_MAX_CHARS {
            break;
        }
        out.push_str(&format!("- (#{}) {}\n", m.id, m.text));
    }
    Ok(out)
}

/// `- (#id, YYYY-MM-DD) text` lines.
pub fn render_items(items: &[Memory]) -> String {
    items
        .iter()
        .map(|m| {
            let date = chrono::DateTime::from_timestamp_millis(m.created_at)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d")
                        .to_string()
                })
                .unwrap_or_default();
            format!("- (#{}, {date}) {}\n", m.id, m.text)
        })
        .collect()
}

/// Profile + recent log of a scope as markdown ("" when empty).
pub fn render_for_prompt(core: &Core, scope: Scope) -> anyhow::Result<String> {
    let mut out = String::new();
    let profile = profile_text(core, scope)?;
    if !profile.is_empty() {
        out.push_str("## Profile\n\n");
        out.push_str(&profile);
    }
    let log = relevant_log(core, scope, "", LOG_LIMIT)?;
    if !log.is_empty() {
        out.push_str(if out.is_empty() {
            "## Log\n\n"
        } else {
            "\n## Log\n\n"
        });
        out.push_str(&render_items(&log));
    }
    Ok(out)
}

/// Projects whose lead bot is `bot_id`: (id, name).
pub fn led_projects(core: &Core, bot_id: i64) -> anyhow::Result<Vec<(i64, String)>> {
    core.db.with(|c| {
        let mut stmt = c.prepare("SELECT id, name FROM projects WHERE bot_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map([bot_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Hard-deletes expired notes.
pub fn purge_expired(core: &Core) -> anyhow::Result<usize> {
    core.db.with(|c| {
        Ok(c.execute(
            "DELETE FROM memories WHERE expires_at IS NOT NULL AND expires_at <= ?1",
            [now_ms()],
        )?)
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateReport {
    pub added: usize,
    pub replaced: usize,
    pub removed: usize,
    /// Ops dropped: unseen ids, bad layers, cap overflow.
    pub rejected: usize,
}

#[derive(Deserialize)]
struct Ops {
    #[serde(default)]
    ops: Vec<Op>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Add { layer: String, text: String },
    Replace { id: i64, text: String },
    Remove { id: i64 },
}

const UPDATE_PROMPT: &str = "You maintain the long-term memory of a persistent assistant. \
Read the current memory items and the latest turn, then reply with ONLY a JSON object:\n\
{\"ops\": [{\"op\": \"add\", \"layer\": \"profile|log|note\", \"text\": \"...\"}, {\"op\": \"replace\", \"id\": 12, \"text\": \"...\"}, {\"op\": \"remove\", \"id\": 7}]}\n\
Layers: profile = durable facts about the user and their preferences (keep it short; max 100 facts / 4000 chars); \
log = a dated event worth recalling later (one line); note = short-term context that stops mattering within days.\n\
Rules: only replace/remove ids listed below; prefer replace over add when a fact changed; \
skip small talk and anything already stored; reply {\"ops\": []} when nothing is worth remembering.";

/// Post-turn update pass: one LLM call shown the profile and recent log (with ids) plus the turn.
/// Replace/remove ops may only target the ids that were shown.
pub async fn update_pass(
    core: &Core,
    bot_id: i64,
    model: &Model,
    turn: &[Message],
) -> anyhow::Result<UpdateReport> {
    let scope = Scope::Bot(bot_id);
    let profile = list(core, scope, Some("profile"))?;
    let query: Vec<String> = turn
        .iter()
        .filter(|m| matches!(m, Message::User { .. }))
        .map(thread::visible_text)
        .collect();
    let log = relevant_log(core, scope, &query.join(" "), LOG_LIMIT)?;
    let shown: HashSet<i64> = profile.iter().chain(&log).map(|m| m.id).collect();

    let mut prompt = String::from("# Current profile\n\n");
    prompt.push_str(&if profile.is_empty() {
        "(empty)\n".into()
    } else {
        render_items(&profile)
    });
    prompt.push_str("\n# Recent log\n\n");
    prompt.push_str(&if log.is_empty() {
        "(empty)\n".into()
    } else {
        render_items(&log)
    });
    prompt.push_str("\n# Latest turn\n\n");
    prompt.push_str(&transcript(turn, 20_000));

    let ctx = Context {
        system: vec![SystemBlock {
            text: UPDATE_PROMPT.into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![router::Content::Text { text: prompt }],
            timestamp: now_ms(),
        }],
        tools: vec![],
    };
    let opts = StreamOptions {
        max_tokens: Some(2_000),
        ..Default::default()
    };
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
    let ops = parse_ops(&thread::visible_text(&reply))?;

    let mut report = UpdateReport::default();
    for op in ops {
        let (name, layer, result) = match op {
            Op::Add { layer, text } if layer != "archive" => {
                let r = add(core, scope, &layer, &text, None).map(|_| ());
                ("add", Some(layer), r)
            }
            Op::Replace { id, text } if shown.contains(&id) => {
                let layer = get(core, id).ok().map(|m| m.layer);
                ("replace", layer, update(core, id, &text))
            }
            Op::Remove { id } if shown.contains(&id) => {
                let layer = get(core, id).ok().map(|m| m.layer);
                ("remove", layer, delete(core, id))
            }
            _ => (
                "rejected",
                None,
                Err(anyhow::anyhow!("op targets an id that was not shown")),
            ),
        };
        match result {
            Ok(()) => {
                match name {
                    "add" => report.added += 1,
                    "replace" => report.replaced += 1,
                    _ => report.removed += 1,
                }
                if let Err(e) =
                    stats::record_memory_op(core, Some(bot_id), name, layer.as_deref(), 1)
                {
                    tracing::warn!("record_memory_op failed: {e:#}");
                }
            }
            Err(e) => {
                tracing::debug!("memory update op dropped: {e:#}");
                report.rejected += 1;
            }
        }
    }
    Ok(report)
}

fn parse_ops(reply: &str) -> anyhow::Result<Vec<Op>> {
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        anyhow::bail!("memory update reply has no JSON object");
    };
    anyhow::ensure!(start < end, "memory update reply has no JSON object");
    let ops: Ops = serde_json::from_str(&reply[start..=end])?;
    Ok(ops.ops)
}

/// Compact text rendering of messages for one-off prompts, keeping the last `max_chars`.
pub fn transcript(messages: &[Message], max_chars: usize) -> String {
    let mut out = String::new();
    for m in messages {
        let (who, body) = match m {
            Message::User { .. } => ("User", thread::visible_text(m)),
            Message::Assistant { content, .. } => {
                let mut s = thread::visible_text(m);
                for c in content {
                    if let router::Content::ToolCall {
                        name, arguments, ..
                    } = c
                    {
                        s.push_str(&format!(
                            "\n[called {name} {}]",
                            clip(&arguments.to_string(), 200)
                        ));
                    }
                }
                ("Assistant", s)
            }
            Message::ToolResult { tool_name, .. } => (
                "Tool",
                format!("{tool_name}: {}", clip(&thread::visible_text(m), 500)),
            ),
        };
        out.push_str(&format!("{who}: {}\n\n", body.trim()));
    }
    let n = out.chars().count();
    if n > max_chars {
        out.chars().skip(n - max_chars).collect()
    } else {
        out
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil;
    use crate::bots::{self, BotInput};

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

    #[test]
    fn fts_search_scopes_and_caps() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let (a, b) = (bot(&core), bot(&core));
        add(&core, Scope::Bot(a), "profile", "Likes green tea", None).unwrap();
        let kyoto = add(&core, Scope::Bot(a), "log", "Visited Kyoto in spring", None).unwrap();
        add(&core, Scope::Bot(a), "archive", "東京に住んでいる", None).unwrap();
        add(&core, Scope::Bot(b), "log", "Kyoto trip planned", None).unwrap();

        let hits = search(&core, Scope::Bot(a), "kyoto trip", None, 10).unwrap();
        assert_eq!(hits.iter().map(|m| m.id).collect::<Vec<_>>(), vec![kyoto]);
        assert!(
            search(&core, Scope::Bot(a), "kyoto", Some("profile"), 10)
                .unwrap()
                .is_empty()
        );
        // CJK has no word breaks: substring fallback.
        assert_eq!(
            search(&core, Scope::Bot(a), "東京", None, 10)
                .unwrap()
                .len(),
            1
        );
        // FTS follows updates and deletes.
        update(&core, kyoto, "Visited Osaka").unwrap();
        assert!(
            search(&core, Scope::Bot(a), "kyoto", None, 10)
                .unwrap()
                .is_empty()
        );
        delete(&core, kyoto).unwrap();
        assert!(
            search(&core, Scope::Bot(a), "osaka", None, 10)
                .unwrap()
                .is_empty()
        );

        // Expired notes are invisible and purged.
        add(&core, Scope::Bot(a), "note", "stale", Some(now_ms() - 1)).unwrap();
        let fresh = add(&core, Scope::Bot(a), "note", "fresh", None).unwrap();
        assert_eq!(
            list(&core, Scope::Bot(a), Some("note"))
                .unwrap()
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![fresh]
        );
        assert!(get(&core, fresh).unwrap().expires_at.unwrap() > now_ms() + NOTE_TTL_MS - 60_000);
        assert_eq!(purge_expired(&core).unwrap(), 1);

        // Profile cap.
        for i in 0..PROFILE_MAX_FACTS {
            add(&core, Scope::Bot(b), "profile", &format!("fact {i}"), None).unwrap();
        }
        let err = add(&core, Scope::Bot(b), "profile", "one too many", None).unwrap_err();
        assert!(err.to_string().contains("profile is full"));
        assert!(
            add(
                &core,
                Scope::Bot(a),
                "profile",
                &"x".repeat(PROFILE_MAX_CHARS),
                None
            )
            .is_err()
        );
        assert!(add(&core, Scope::Bot(b), "bogus", "x", None).is_err());
    }

    #[tokio::test]
    async fn update_pass_only_touches_shown_ids() {
        // Fresh DB ids are deterministic: profile #1, logs #2..=#36; only the newest 30 logs (#7..) are shown.
        let (profile, unseen, shown_log) = (1, 2, 36);
        let ops = [
            format!(r#"{{"op":"remove","id":{unseen}}}"#),
            format!(r#"{{"op":"replace","id":{},"text":"changed"}}"#, unseen + 1),
            r#"{"op":"replace","id":99999,"text":"x"}"#.into(),
            format!(r#"{{"op":"remove","id":{profile}}}"#),
            format!(r#"{{"op":"replace","id":{shown_log},"text":"event updated"}}"#),
            r#"{"op":"add","layer":"profile","text":"Prefers Rust"}"#.into(),
        ];
        let reply = format!(r#"Sure: {{"ops":[{}]}}"#, ops.join(","));
        let (core, llm, _dir) = testutil::core(vec![ScriptedLlm::text(&reply)], 200_000);
        let b = bot(&core);
        assert_eq!(
            add(&core, Scope::Bot(b), "profile", "Name is Naoto", None).unwrap(),
            profile
        );
        for i in 0..LOG_LIMIT + 5 {
            add(&core, Scope::Bot(b), "log", &format!("event {i}"), None).unwrap();
        }

        let turn = vec![Message::User {
            content: vec![router::Content::Text { text: "hi".into() }],
            timestamp: 0,
        }];
        let report = update_pass(&core, b, &testutil::model(200_000), &turn)
            .await
            .unwrap();
        assert_eq!(
            report,
            UpdateReport {
                added: 1,
                replaced: 1,
                removed: 1,
                rejected: 3
            }
        );
        assert!(get(&core, unseen).is_ok(), "unseen id must survive");
        assert_eq!(get(&core, unseen + 1).unwrap().text, "event 1");
        assert!(get(&core, profile).is_err());
        assert_eq!(get(&core, shown_log).unwrap().text, "event updated");
        assert_eq!(
            list(&core, Scope::Bot(b), Some("profile")).unwrap()[0].text,
            "Prefers Rust"
        );
        let prompt = thread::visible_text(&llm.seen.lock().unwrap()[0].messages[0]);
        assert!(
            prompt.contains(&format!("(#{profile},")) && !prompt.contains(&format!("(#{unseen},")),
            "{prompt}"
        );
    }
}
