//! OWNER: CoreBots. Memory consolidation (M10 P2): one LLM pass per bot that keeps pinned memory small.
//!
//! The pass sees USER.md (and may rewrite it to drop what memories already say, take in user facts found
//! in memories, or tidy it under its size cap), the bot's pinned and indexed memories (and those of its led projects), the stale ones,
//! recently expired ones and search memories related to them, and may merge, rewrite, retitle, demote,
//! promote or expire them. It never hard-deletes: merged-away memories are demoted to `search` with a
//! `merged into #id` title. Every run leaves one `search` memory (`source = consolidation`) describing
//! what it did, and clears `bots.memory_consolidate_pending`.
//!
//! When it runs (serialized per bot with the update pass and compaction, see `bots.rs`):
//! - right after a compaction, before the new epoch's prefix is rendered;
//! - when the bot has been idle for an hour and consolidation is pending or pinned memory is over 80%
//!   of its budget (`due`); the provider cache is cold then, so re-rendering the prefix costs nothing;
//! - on request (`bots::consolidate`, the "consolidate now" button).

use std::collections::{HashMap, HashSet};

use ioti_router::{Context, Message, Model, SystemBlock};
use serde::{Deserialize, Serialize};

use crate::agent::{self, Attribution};
use crate::memory::{self, Memory, NewMemory, Patch, Scope};
use crate::{Core, now_ms, persona, stats, thread};

/// Idle time after which a pending bot consolidates.
pub const IDLE_MS: i64 = 60 * 60 * 1000;
/// Pinned usage (share of its budget) above which an idle bot consolidates. Same as `memory::CONSOLIDATE_AT`.
const OVER_AT: f64 = 0.8;
// ponytail: fixed caps keep the prompt bounded; page through indexed memories if bots outgrow them.
/// Most recent indexed memories shown per scope.
const INDEXED_LIMIT: usize = 150;
/// Related, stale or expired search memories shown.
const SEARCH_LIMIT: usize = 30;
/// Body chars shown per memory; longer bodies are clipped and may not be rewritten or merged.
const TEXT_CHARS: usize = 2_000;

/// What one pass did.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Report {
    /// Memories merged away (demoted into another).
    pub merged: usize,
    pub rewritten: usize,
    pub retitled: usize,
    pub demoted: usize,
    pub promoted: usize,
    pub rejected: usize,
    /// USER.md was rewritten (deduplicated against memory, or tidied under its size cap).
    pub user_md: bool,
    /// The `source = consolidation` memory describing the run.
    pub log_id: i64,
}

/// Model and effort for the pass: the bot's `smol` role (which falls back to its `default` role). The
/// setting `memory_model` ("provider/id") overrides the model only.
pub fn model(core: &Core, bot_id: i64) -> anyhow::Result<(Model, Option<ioti_router::Effort>)> {
    let bot = crate::bots::get(core, bot_id)?;
    let smol = crate::roles::for_bot(&bot, crate::roles::SMOL)?;
    let model_ref = match core.db.setting::<String>("memory_model")? {
        Some(m) if !m.trim().is_empty() => m,
        _ => smol.model,
    };
    let model = core
        .catalog
        .get(&model_ref)
        .ok_or_else(|| anyhow::anyhow!("unknown model `{model_ref}` (setting memory_model)"))?;
    Ok((model, smol.effort))
}

/// Estimated pinned tokens of a scope and its budget cap (`memory::pinned_cap`).
pub fn pinned_usage(core: &Core, scope: Scope) -> anyhow::Result<(usize, usize)> {
    let cap = memory::pinned_cap(core, &memory::budget(core), scope);
    // ponytail: mirrors memory::line_full (how a pinned memory renders) to stay out of memory.rs.
    let used = memory::list(core, scope, Some("pinned"))?
        .iter()
        .map(|m| {
            let mark = if m.stale { " [needs review]" } else { "" };
            memory::tokens(&format!("- (#{}) {}{mark}\n", m.id, m.text))
        })
        .sum();
    Ok((used, cap))
}

/// The bot's own scope followed by its led projects (most recently active first).
fn scopes(core: &Core, bot_id: i64) -> anyhow::Result<Vec<(Scope, String)>> {
    let mut out = vec![(crate::bots::scope(bot_id), "Bot".to_string())];
    for (pid, name) in crate::projects::led(core, bot_id)? {
        out.push((crate::projects::scope(pid), format!("Project {name}")));
    }
    Ok(out)
}

/// The speakers memories are kept about (design-multi-speaker 4.6, shared by every bot since design-crate-split
/// 5.7.3), each a section of its own. They are consolidated in a call of their own, without USER.md (`run`).
fn channel_scopes(core: &Core, _bot_id: i64) -> anyhow::Result<Vec<(Scope, String)>> {
    Ok(memory::scope_ids(core, crate::channel::SPEAKER)?
        .into_iter()
        .map(|speaker| {
            (
                crate::channel::speaker_scope(speaker),
                format!("Speaker {}", memory::speaker_label(core, speaker)),
            )
        })
        .collect())
}

fn over_budget(core: &Core, bot_id: i64) -> anyhow::Result<bool> {
    for (scope, _) in scopes(core, bot_id)?
        .into_iter()
        .chain(channel_scopes(core, bot_id)?)
    {
        let (used, cap) = pinned_usage(core, scope)?;
        if used as f64 > cap as f64 * OVER_AT {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Last activity in the bot's conversations (ms), if any: the default one and those with a channel, since they
/// all share the memory (design-thread-unification 2.3, 16).
pub(crate) fn last_activity(core: &Core, bot_id: i64) -> anyhow::Result<Option<i64>> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT MAX(e.created_at) FROM events e JOIN threads t ON t.id = e.thread_id
             WHERE t.bot_id = ?1 AND (t.address IS NOT NULL OR t.id IN (SELECT thread_id FROM bots WHERE id = ?1))",
            [bot_id],
            |r| r.get(0),
        )?)
    })
}

/// Time of the last finished pass, from its log memory.
fn last_run(core: &Core, bot_id: i64) -> anyhow::Result<Option<i64>> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT MAX(created_at) FROM memories WHERE scope_kind = 'bot' AND scope_id = ?1 AND source = 'consolidation'",
            [bot_id],
            |r| r.get(0),
        )?)
    })
}

/// Whether an idle pass should run at `now`. `last_attempt` is the last attempt this process made (failed
/// passes leave no log memory). Pending bots retry at most hourly; over-budget bots that are not pending
/// rerun only after new activity, since rerunning on unchanged input would change nothing.
pub fn due(core: &Core, bot_id: i64, now: i64, last_attempt: Option<i64>) -> anyhow::Result<bool> {
    let activity = last_activity(core, bot_id)?;
    if activity.is_some_and(|a| now - a < IDLE_MS) {
        return Ok(false);
    }
    let last = last_attempt.max(last_run(core, bot_id)?);
    if memory::consolidation_pending(core, bot_id)? {
        return Ok(last.is_none_or(|l| now - l >= IDLE_MS));
    }
    Ok(over_budget(core, bot_id)? && last.is_none_or(|l| activity.is_some_and(|a| a > l)))
}

fn clear_pending(core: &Core, bot_id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "UPDATE bots SET memory_consolidate_pending = 0 WHERE id = ?1",
            [bot_id],
        )?;
        Ok(())
    })
}

const PROMPT: &str = "You consolidate the long-term memory of a persistent assistant. Memories are permanent; \
their visibility decides what the assistant sees without searching: \
pinned = full text always in the prompt (a small token budget, shown per section; keep only durable, frequently needed facts, short), \
indexed = a one-line title in the prompt, body fetched on demand, \
search = found only by searching.\n\
Reply with ONLY a JSON object:\n\
{\"ops\": [\
{\"op\": \"merge\", \"ids\": [3, 8], \"text\": \"...\", \"title\": \"...\", \"visibility\": \"indexed\"}, \
{\"op\": \"rewrite\", \"id\": 5, \"text\": \"...\", \"title\": \"...\"}, \
{\"op\": \"set_title\", \"id\": 6, \"title\": \"...\"}, \
{\"op\": \"demote\", \"id\": 7, \"visibility\": \"indexed\"}, \
{\"op\": \"promote\", \"id\": 9, \"visibility\": \"indexed\"}, \
{\"op\": \"expire\", \"id\": 4}, \
{\"op\": \"user_rewrite\", \"text\": \"...\"}]}\n\
merge: combine duplicates or closely related memories of the same section into the first id; the others stay searchable. \
rewrite: shorten or correct a memory, keeping every fact that still matters. \
set_title: give an indexed memory a short, specific title. \
demote: pinned to indexed (or search), indexed to search, for detail that is rarely needed. \
promote: only for something clearly needed in most conversations. \
expire: no longer true or relevant (it becomes search). \
user_rewrite: replace the whole of USER.md (shown first). USER.md is the user's profile shared by all of the user's \
assistants: who they are, their preferences, how they communicate and work. Memories are events and working knowledge. \
When a memory restates something in USER.md, expire it (or rewrite it without that part); when a memory holds a durable \
fact about the user that USER.md lacks, add it to USER.md with user_rewrite and expire or rewrite the memory. Keep \
USER.md under its size limit, in its language and Markdown structure, and leave it alone when it is already tidy. \
Items marked [needs review] may be outdated: rewrite, demote or expire them. \
An `invalid when` line is the condition under which a memory stops being true: when the other memories or the dates \
show it has been met, expire the memory (or rewrite it if only part became false). \
Rules: only use ids listed below; never invent facts; bring pinned usage under 80% of its budget when it is over; \
reply {\"ops\": []} when the memory is already tidy.";

/// `PROMPT` for the memory of the bot's channels and the people there: no USER.md (design-multi-speaker 4.3).
const CHANNEL_PROMPT: &str = "You consolidate the long-term memory a persistent assistant keeps about the places it \
talks in and the people there. Memories are permanent; \
their visibility decides what the assistant sees without searching: \
pinned = full text always in the prompt (a small token budget, shown per section; keep only durable, frequently needed facts, short), \
indexed = a one-line title in the prompt, body fetched on demand, \
search = found only by searching.\n\
Reply with ONLY a JSON object:\n\
{\"ops\": [\
{\"op\": \"merge\", \"ids\": [3, 8], \"text\": \"...\", \"title\": \"...\", \"visibility\": \"indexed\"}, \
{\"op\": \"rewrite\", \"id\": 5, \"text\": \"...\", \"title\": \"...\"}, \
{\"op\": \"set_title\", \"id\": 6, \"title\": \"...\"}, \
{\"op\": \"demote\", \"id\": 7, \"visibility\": \"indexed\"}, \
{\"op\": \"promote\", \"id\": 9, \"visibility\": \"indexed\"}, \
{\"op\": \"expire\", \"id\": 4}]}\n\
merge: combine duplicates or closely related memories of the same section into the first id; the others stay searchable. \
rewrite: shorten or correct a memory, keeping every fact that still matters. \
set_title: give an indexed memory a short, specific title. \
demote: pinned to indexed (or search), indexed to search, for detail that is rarely needed. \
promote: only for something clearly needed in most conversations. \
expire: no longer true or relevant (it becomes search). \
Items marked [needs review] may be outdated: rewrite, demote or expire them. \
An `invalid when` line is the condition under which a memory stops being true: when the other memories or the dates \
show it has been met, expire the memory (or rewrite it if only part became false). \
Rules: only use ids listed below; never invent facts; bring pinned usage under 80% of its budget when it is over; \
reply {\"ops\": []} when the memory is already tidy.";

/// Appends the section of `scope` to `prompt` (and its memories to `shown`); a section other than the bot's own
/// with no pinned or indexed memory is left out.
fn section(
    core: &Core,
    scope: Scope,
    label: &str,
    prompt: &mut String,
    shown: &mut HashMap<i64, Memory>,
    clipped: &mut HashSet<i64>,
    titles: &mut Vec<String>,
) -> anyhow::Result<()> {
    let all = memory::list(core, scope, None)?;
    let pinned: Vec<Memory> = all
        .iter()
        .filter(|m| m.visibility == "pinned")
        .cloned()
        .collect();
    let indexed: Vec<Memory> = all
        .iter()
        .filter(|m| m.visibility == "indexed")
        .cloned()
        .collect();
    let indexed = indexed[indexed.len().saturating_sub(INDEXED_LIMIT)..].to_vec();
    if scope.kind != crate::bots::KIND && pinned.is_empty() && indexed.is_empty() {
        return Ok(());
    }
    let (used, cap) = pinned_usage(core, scope)?;
    prompt.push_str(&format!(
        "# {label} memories\n\n## Pinned (about {used} of {cap} tokens)\n\n{}\n## Indexed\n\n{}\n",
        render(&pinned, clipped),
        render(&indexed, clipped)
    ));
    titles.extend(pinned.iter().chain(&indexed).map(Memory::index_title));
    shown.extend(pinned.into_iter().chain(indexed).map(|m| (m.id, m)));
    Ok(())
}

fn date(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default()
}

fn render(items: &[Memory], clipped: &mut HashSet<i64>) -> String {
    if items.is_empty() {
        return "(none)\n".into();
    }
    let mut out = String::new();
    for m in items {
        let stale = if m.stale { " [needs review]" } else { "" };
        let mut text: String = m.text.chars().take(TEXT_CHARS).collect();
        if text.len() < m.text.len() {
            text.push_str(" [clipped]");
            clipped.insert(m.id);
        }
        out.push_str(&format!(
            "- #{} {}, {}, used {}x{stale}\n  title: {}\n  text: {}\n",
            m.id,
            m.visibility,
            date(m.updated_at),
            m.hit_count,
            m.index_title(),
            text.replace('\n', "\n        ")
        ));
        if !m.invalidate_note.trim().is_empty() {
            out.push_str(&format!("  invalid when: {}\n", m.invalidate_note.trim()));
        }
    }
    out
}

#[derive(Deserialize)]
struct Ops {
    #[serde(default)]
    ops: Vec<Op>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    Merge {
        ids: Vec<i64>,
        text: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        visibility: Option<String>,
    },
    Rewrite {
        id: i64,
        text: String,
        #[serde(default)]
        title: Option<String>,
    },
    SetTitle {
        id: i64,
        title: String,
    },
    Demote {
        id: i64,
        #[serde(default)]
        visibility: Option<String>,
    },
    Promote {
        id: i64,
        #[serde(default)]
        visibility: Option<String>,
    },
    Expire {
        id: i64,
    },
    UserRewrite {
        text: String,
    },
}

fn rank(visibility: &str) -> usize {
    memory::VISIBILITIES
        .iter()
        .position(|v| *v == visibility)
        .unwrap_or(memory::VISIBILITIES.len())
}

/// One step down (`down`) or up from `current` when `target` is omitted; rejects moves in the wrong direction.
fn target_visibility(current: &str, target: Option<String>, down: bool) -> anyhow::Result<String> {
    let cur = rank(current);
    let to = match target {
        Some(t) => rank(&t),
        None if down => cur + 1,
        None => cur.wrapping_sub(1),
    };
    let ok = if down { to > cur } else { to < cur };
    anyhow::ensure!(
        ok && to < memory::VISIBILITIES.len(),
        "cannot {} a {current} memory to that visibility",
        if down { "demote" } else { "promote" }
    );
    Ok(memory::VISIBILITIES[to].to_string())
}

/// Runs one pass now. Not serialized: the runtime calls it through the bot queue (`bots::consolidate`).
pub async fn run(core: &Core, bot_id: i64) -> anyhow::Result<Report> {
    let (model, effort) = model(core, bot_id)?;
    let now = now_ms();
    let mut shown: HashMap<i64, Memory> = HashMap::new();
    let mut clipped = HashSet::new();
    let user_md = persona::read_user(core);
    let mut prompt = format!(
        "# USER.md ({} of {} characters)\n\n{}\n\n",
        persona::chars(&user_md),
        persona::user_max(core),
        if user_md.trim().is_empty() {
            "(empty)"
        } else {
            user_md.trim()
        }
    );
    let mut titles = Vec::new();

    for (scope, label) in scopes(core, bot_id)? {
        section(
            core,
            scope,
            &label,
            &mut prompt,
            &mut shown,
            &mut clipped,
            &mut titles,
        )?;
    }

    // Search memories: stale or recently expired ones first, then those related to the shown titles.
    let scope = crate::bots::scope(bot_id);
    let mut search: Vec<Memory> = memory::list(core, scope, Some("search"))?
        .into_iter()
        .rev()
        .filter(|m| m.source != "consolidation")
        .filter(|m| m.stale || m.expires_at.is_some_and(|e| e <= now))
        .take(SEARCH_LIMIT)
        .collect();
    for m in memory::relevant(core, scope, "search", &titles.join(" "), SEARCH_LIMIT)? {
        if search.len() < SEARCH_LIMIT
            && m.source != "consolidation"
            && !search.iter().any(|s| s.id == m.id)
        {
            search.push(m);
        }
    }
    prompt.push_str(&format!(
        "# Search memories (stale, expired or related)\n\n{}",
        render(&search, &mut clipped)
    ));
    shown.extend(search.into_iter().map(|m| (m.id, m)));

    let ops = if shown.is_empty() {
        Vec::new()
    } else {
        ask(core, bot_id, &model, effort, PROMPT, prompt).await?
    };
    let mut report = Report::default();
    let mut log = Vec::new();
    let mut user_ops = Vec::new();
    for op in ops {
        if let Op::UserRewrite { text } = op {
            user_ops.push(persona::UserOp::Rewrite(text));
            continue;
        }
        match apply(core, &shown, &clipped, op, &mut report) {
            Ok(line) => log.push(line),
            Err(e) => {
                tracing::debug!("consolidation op dropped: {e:#}");
                report.rejected += 1;
            }
        }
    }
    // The channels' and the speakers' memory: a call of its own that never sees or writes USER.md, so nothing of
    // theirs reaches the owner's profile; merges stay within a section either way (`apply`).
    let (mut shown, mut clipped, mut prompt) = (HashMap::new(), HashSet::new(), String::new());
    for (scope, label) in channel_scopes(core, bot_id)? {
        section(
            core,
            scope,
            &label,
            &mut prompt,
            &mut shown,
            &mut clipped,
            &mut Vec::new(),
        )?;
    }
    if !shown.is_empty() {
        for op in ask(core, bot_id, &model, effort, CHANNEL_PROMPT, prompt).await? {
            let applied = match op {
                Op::UserRewrite { .. } => Err(anyhow::anyhow!("USER.md is not in this pass")),
                op => apply(core, &shown, &clipped, op, &mut report),
            };
            match applied {
                Ok(line) => log.push(line),
                Err(e) => {
                    tracing::debug!("consolidation op dropped: {e:#}");
                    report.rejected += 1;
                }
            }
        }
    }
    // USER.md: the pass's rewrite (capped, tidied when over), else a tidy when a manual edit left it over.
    let change = persona::apply_user_ops(core, bot_id, &model, effort, &user_ops).await?;
    report.rejected += change.rejected;
    report.user_md = change.changed;
    if change.changed {
        log.push("rewrote USER.md".into());
    } else {
        match persona::tidy_if_over(core, bot_id, &model, effort).await {
            Ok(true) => {
                report.user_md = true;
                log.push("tidied USER.md under its size limit".into());
            }
            Ok(false) => {}
            Err(e) => tracing::warn!("USER.md tidy failed: {e:#}"),
        }
    }
    let applied = report.merged
        + report.rewritten
        + report.retitled
        + report.demoted
        + report.promoted
        + usize::from(report.user_md);
    if let Err(e) = stats::record_memory_op(core, Some(bot_id), "consolidate", None, applied as i64)
    {
        tracing::warn!("record_memory_op failed: {e:#}");
    }
    let mut text = format!("Memory consolidation on {}: ", date(now));
    if log.is_empty() {
        text.push_str("no changes");
    } else {
        text.push_str(&log.join("; "));
    }
    if report.rejected > 0 {
        text.push_str(&format!(" ({} ops rejected)", report.rejected));
    }
    report.log_id = memory::add(
        core,
        scope,
        &NewMemory::new("search", &text, "consolidation"),
    )?;
    // Writes above may have re-marked it; the pass is done either way.
    clear_pending(core, bot_id)?;
    Ok(report)
}

async fn ask(
    core: &Core,
    bot_id: i64,
    model: &Model,
    effort: Option<ioti_router::Effort>,
    system: &str,
    prompt: String,
) -> anyhow::Result<Vec<Op>> {
    let ctx = Context {
        system: vec![SystemBlock {
            text: system.into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![ioti_router::Content::Text { text: prompt }],
            timestamp: now_ms(),
        }],
        tools: vec![],
    };
    let opts = crate::roles::background_opts(8_000, effort);
    let attribution = Attribution {
        thread_kind: "memory".into(),
        scope: Some(crate::bots::scope(bot_id)),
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
    let reply = thread::visible_text(&reply);
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        anyhow::bail!("consolidation reply has no JSON object");
    };
    anyhow::ensure!(start < end, "consolidation reply has no JSON object");
    Ok(serde_json::from_str::<Ops>(&reply[start..=end])?.ops)
}

/// Applies one op to memories that were shown; returns its log line.
fn apply(
    core: &Core,
    shown: &HashMap<i64, Memory>,
    clipped: &HashSet<i64>,
    op: Op,
    report: &mut Report,
) -> anyhow::Result<String> {
    let get = |id: i64| {
        shown
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("memory #{id} was not shown"))
    };
    let full = |id: i64| {
        anyhow::ensure!(!clipped.contains(&id), "memory #{id} was clipped");
        Ok(())
    };
    match op {
        Op::Merge {
            ids,
            text,
            title,
            visibility,
        } => {
            let mut uniq = Vec::new();
            for id in ids {
                if !uniq.contains(&id) {
                    uniq.push(id);
                }
            }
            anyhow::ensure!(uniq.len() >= 2, "merge needs at least two ids");
            let into = get(uniq[0])?;
            for &id in &uniq {
                let m = get(id)?;
                full(id)?;
                anyhow::ensure!(m.scope == into.scope, "merge across sections");
            }
            memory::update(
                core,
                into.id,
                &Patch {
                    text: Some(text),
                    title,
                    visibility,
                    ..Default::default()
                },
            )?;
            for &id in &uniq[1..] {
                let m = get(id)?;
                memory::update(
                    core,
                    id,
                    &Patch {
                        visibility: Some("search".into()),
                        title: Some(format!("merged into #{}: {}", into.id, m.index_title())),
                        ..Default::default()
                    },
                )?;
            }
            report.merged += uniq.len() - 1;
            let rest: Vec<String> = uniq[1..].iter().map(|id| format!("#{id}")).collect();
            Ok(format!("merged {} into #{}", rest.join(", "), into.id))
        }
        Op::Rewrite { id, text, title } => {
            get(id)?;
            full(id)?;
            memory::update(
                core,
                id,
                &Patch {
                    text: Some(text),
                    title,
                    ..Default::default()
                },
            )?;
            report.rewritten += 1;
            Ok(format!("rewrote #{id}"))
        }
        Op::SetTitle { id, title } => {
            get(id)?;
            anyhow::ensure!(!title.trim().is_empty(), "empty title");
            memory::update(
                core,
                id,
                &Patch {
                    title: Some(title),
                    ..Default::default()
                },
            )?;
            report.retitled += 1;
            Ok(format!("retitled #{id}"))
        }
        Op::Demote { id, visibility } => {
            let to = target_visibility(&get(id)?.visibility, visibility, true)?;
            memory::update(core, id, &Patch::visibility(&to))?;
            report.demoted += 1;
            Ok(format!("demoted #{id} to {to}"))
        }
        Op::Expire { id } => {
            let to = target_visibility(&get(id)?.visibility, Some("search".into()), true)?;
            memory::update(core, id, &Patch::visibility(&to))?;
            report.demoted += 1;
            Ok(format!("expired #{id}"))
        }
        Op::Promote { id, visibility } => {
            let to = target_visibility(&get(id)?.visibility, visibility, false)?;
            memory::update(core, id, &Patch::visibility(&to))?;
            report.promoted += 1;
            Ok(format!("promoted #{id} to {to}"))
        }
        Op::UserRewrite { .. } => anyhow::bail!("USER.md ops are applied by `run`"),
    }
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::bots::{self, BotInput};

    const NOOP: &str = r#"{"ops":[]}"#;

    fn bot(core: &Core) -> crate::bots::Bot {
        bots::create(
            core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn add(core: &Core, bot_id: i64, visibility: &str, text: &str) -> i64 {
        memory::add(
            core,
            crate::bots::scope(bot_id),
            &NewMemory::new(visibility, text, "user"),
        )
        .unwrap()
    }

    fn set_pending(core: &Core, bot_id: i64, on: bool) {
        core.db
            .with(|c| {
                c.execute(
                    "UPDATE bots SET memory_consolidate_pending = ?2 WHERE id = ?1",
                    rusqlite::params![bot_id, on],
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn system_text(c: &Context) -> String {
        c.system.iter().map(|b| b.text.as_str()).collect()
    }

    #[tokio::test]
    async fn run_merges_rewrites_and_demotes_without_deleting() {
        // Fresh DB: the memories below get ids 1..=5 (asserted), so the reply can be scripted up front.
        let (a, dup, ev, old, s) = (1, 2, 3, 4, 5);
        let reply = serde_json::json!({"ops": [
            {"op": "merge", "ids": [a, dup], "text": "Likes green tea, every morning"},
            {"op": "set_title", "id": ev, "title": "Kickoff meeting"},
            {"op": "demote", "id": old},
            {"op": "rewrite", "id": s, "text": "Tea shops: Ippodo"},
            {"op": "rewrite", "id": 9999, "text": "not shown"},
            {"op": "promote", "id": a},
            {"op": "demote", "id": ev, "visibility": "pinned"},
        ]});
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text(&reply.to_string()),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let b = bot(&core);
        let ids = [
            add(&core, b.id, "pinned", "Likes green tea"),
            add(&core, b.id, "pinned", "Drinks green tea every morning"),
            add(
                &core,
                b.id,
                "indexed",
                "Kickoff meeting on Monday with the design team",
            ),
            add(&core, b.id, "indexed", "Was planning a trip to Kyoto"),
            add(&core, b.id, "search", "Old tea shop list"),
        ];
        assert_eq!(ids, [a, dup, ev, old, s]);
        memory::update(
            &core,
            old,
            &Patch {
                invalidate_note: Some("the Kyoto trip is over".into()),
                ..Default::default()
            },
        )
        .unwrap();
        set_pending(&core, b.id, true);
        let before = memory::list(&core, crate::bots::scope(b.id), None)
            .unwrap()
            .len();

        let r = run(&core, b.id).await.unwrap();
        assert_eq!(
            (
                r.merged,
                r.rewritten,
                r.retitled,
                r.demoted,
                r.promoted,
                r.rejected
            ),
            (1, 1, 1, 1, 0, 3)
        );
        let prompt = thread::visible_text(&llm.seen.lock().unwrap()[0].messages[0]);
        for id in [a, dup, ev, old] {
            assert!(prompt.contains(&format!("#{id} ")), "{prompt}");
        }
        assert!(system_text(&llm.seen.lock().unwrap()[0]).starts_with("You consolidate"));
        assert!(
            prompt.contains("invalid when: the Kyoto trip is over"),
            "{prompt}"
        );

        let all = memory::list(&core, crate::bots::scope(b.id), None).unwrap();
        assert_eq!(all.len(), before + 1, "nothing deleted, one log added");
        let m = |id| memory::get(&core, id).unwrap();
        assert_eq!(m(a).text, "Likes green tea, every morning");
        assert_eq!(m(a).visibility, "pinned");
        assert_eq!(m(dup).visibility, "search");
        assert!(m(dup).title.starts_with(&format!("merged into #{a}")));
        assert_eq!(m(dup).text, "Drinks green tea every morning");
        assert_eq!(m(ev).title, "Kickoff meeting");
        assert_eq!(m(ev).visibility, "indexed");
        assert_eq!(m(old).visibility, "search");
        assert_eq!(m(s).text, "Tea shops: Ippodo");
        let log = m(r.log_id);
        assert_eq!(
            (log.source.as_str(), log.visibility.as_str()),
            ("consolidation", "search")
        );
        assert!(
            log.text.contains(&format!("merged #{dup} into #{a}")),
            "{}",
            log.text
        );
        assert!(log.text.contains("3 ops rejected"), "{}", log.text);
        assert!(!memory::consolidation_pending(&core, b.id).unwrap());

        // The log of a past run is not fed back to the next one.
        run(&core, b.id).await.unwrap();
        let prompt = thread::visible_text(&llm.seen.lock().unwrap()[1].messages[0]);
        assert!(!prompt.contains(&format!("#{} ", r.log_id)), "{prompt}");
    }

    /// USER.md is shown first; a memory restating it is expired and a user fact moves into USER.md.
    #[tokio::test]
    async fn run_dedupes_memory_against_user_md() {
        let reply = serde_json::json!({"ops": [
            {"op": "expire", "id": 1},
            {"op": "expire", "id": 2},
            {"op": "user_rewrite", "text": "- Writes in Japanese\n- Dislikes left borders"},
        ]});
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text(&reply.to_string()),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text("- Writes in Japanese"),
            ],
            200_000,
        );
        let b = bot(&core);
        persona::write_user(&core, "- Writes in Japanese\n")
            .await
            .unwrap();
        assert_eq!(add(&core, b.id, "pinned", "The user writes in Japanese"), 1);
        assert_eq!(
            add(&core, b.id, "pinned", "The user dislikes left borders"),
            2
        );
        add(&core, b.id, "pinned", "Repo lives in ~/programs/x");

        let r = run(&core, b.id).await.unwrap();
        assert!(r.user_md);
        let prompt = thread::visible_text(&llm.seen.lock().unwrap()[0].messages[0]);
        assert!(
            prompt.starts_with("# USER.md (21 of 3000 characters)\n\n- Writes in Japanese"),
            "{prompt}"
        );
        assert_eq!(
            persona::read_user(&core),
            "- Writes in Japanese\n- Dislikes left borders\n"
        );
        let vis = |id| memory::get(&core, id).unwrap().visibility;
        assert_eq!(
            (vis(1), vis(2), vis(3)),
            ("search".into(), "search".into(), "pinned".into())
        );
        assert!(
            memory::get(&core, r.log_id)
                .unwrap()
                .text
                .contains("rewrote USER.md")
        );

        // A manual edit over the cap is tidied by the next pass even without a user_rewrite op.
        core.db.set_setting(persona::USER_MAX_KEY, &30).unwrap();
        persona::write_user(&core, &"- long line\n".repeat(5))
            .await
            .unwrap();
        let r = run(&core, b.id).await.unwrap();
        assert!(r.user_md);
        assert_eq!(persona::read_user(&core), "- Writes in Japanese\n");
        assert!(
            memory::get(&core, r.log_id)
                .unwrap()
                .text
                .contains("tidied USER.md")
        );
    }

    #[tokio::test]
    async fn model_setting_overrides_the_bot_model() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let b = bot(&core);
        assert_eq!(model(&core, b.id).unwrap().0.id, "m");
        core.db
            .set_setting("memory_model", &serde_json::json!("nope/x"))
            .unwrap();
        let e = model(&core, b.id).unwrap_err().to_string();
        assert!(e.contains("nope/x") && e.contains("memory_model"), "{e}");
        // The smol role's effort applies even when memory_model overrides the model.
        let input = BotInput {
            name: "Ann".into(),
            model: "test/m".into(),
            model_roles: serde_json::from_value(
                serde_json::json!({"smol": {"model": "nope/y", "effort": "low"}}),
            )
            .unwrap(),
            ..Default::default()
        };
        bots::update(&core, b.id, &input).unwrap();
        core.db
            .set_setting("memory_model", &serde_json::json!("test/m"))
            .unwrap();
        let (m, effort) = model(&core, b.id).unwrap();
        assert_eq!(
            (m.id.as_str(), effort),
            ("m", Some(ioti_router::Effort::Low))
        );
        let opts = crate::roles::background_opts(500, effort);
        assert_eq!(opts.max_tokens, Some(500 + 4_096));
        assert_eq!(opts.reasoning, Some(ioti_router::Effort::Low));
    }

    #[tokio::test]
    async fn due_when_idle_and_pending_or_over_budget() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let b = bot(&core);
        let now = now_ms();
        assert!(!due(&core, b.id, now, None).unwrap(), "nothing to do");
        set_pending(&core, b.id, true);
        assert!(due(&core, b.id, now, None).unwrap());
        assert!(
            !due(&core, b.id, now, Some(now - 60_000)).unwrap(),
            "retried within the hour"
        );
        assert!(due(&core, b.id, now, Some(now - IDLE_MS)).unwrap());

        thread::append_input(
            &core,
            b.thread_id,
            &Message::User {
                content: vec![ioti_router::Content::Text { text: "hi".into() }],
                timestamp: 0,
            },
            "human",
        )
        .unwrap();
        assert!(!due(&core, b.id, now_ms(), None).unwrap(), "not idle");
        let later = now_ms() + IDLE_MS;
        assert!(due(&core, b.id, later, None).unwrap());

        // Over budget but not pending: once per new activity.
        core.db
            .set_setting("memory_budget_pinned", &serde_json::json!(10))
            .unwrap();
        add(&core, b.id, "pinned", &"long fact ".repeat(10));
        set_pending(&core, b.id, false);
        assert!(due(&core, b.id, later, None).unwrap());
        assert!(
            due(&core, b.id, later, Some(now - IDLE_MS)).unwrap(),
            "activity since"
        );
        assert!(
            !due(&core, b.id, later, Some(later - 1)).unwrap(),
            "no activity since"
        );
    }

    /// After a compaction the pass runs before the new epoch renders, in order update pass, compaction,
    /// consolidation, and the next turn sees its result.
    #[tokio::test(flavor = "multi_thread")]
    async fn runs_after_compaction_before_the_next_epoch() {
        let rewrite =
            serde_json::json!({"ops": [{"op": "rewrite", "id": 1, "text": "Likes sencha"}]});
        let mut script: Vec<_> = [
            "hello back",
            r#"{"reconsider":false}"#,
            NOOP,
            "summary one",
            &rewrite.to_string(),
        ]
        .map(ScriptedLlm::text)
        .into();
        script.extend((0..4).map(|_| ScriptedLlm::text(NOOP)));
        let (core, llm, _dir) = testutil::core(script, 1_000);
        let b = bot(&core);
        assert_eq!(add(&core, b.id, "pinned", "Likes green tea"), 1);
        set_pending(&core, b.id, true);
        bots::send_user_message(&core, b.id, "hello".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 5).await;
        eventually(|| !memory::consolidation_pending(&core, b.id).unwrap()).await;
        {
            let seen = llm.seen.lock().unwrap();
            assert!(
                system_text(&seen[2]).starts_with("You maintain"),
                "update pass after action check"
            );
            assert!(
                thread::visible_text(seen[3].messages.last().unwrap())
                    .starts_with("Context compaction"),
                "compaction third"
            );
            assert!(
                system_text(&seen[4]).starts_with("You consolidate"),
                "consolidation last"
            );
            assert!(system_text(&seen[0]).contains("Likes green tea"));
        }
        bots::send_user_message(&core, b.id, "again".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 6).await;
        let next = llm.seen.lock().unwrap()[5].clone();
        assert!(system_text(&next).contains("Likes sencha"));
    }

    /// `bots::consolidate` waits for the turn's memory work, and the next turn re-renders the prefix
    /// within the same epoch.
    #[tokio::test(flavor = "multi_thread")]
    async fn consolidate_now_rerenders_the_prefix() {
        let rewrite =
            serde_json::json!({"ops": [{"op": "rewrite", "id": 1, "text": "Likes sencha"}]});
        let script = [
            "hello back",
            r#"{"reconsider":false}"#,
            NOOP,
            &rewrite.to_string(),
            "ok",
            r#"{"reconsider":false}"#,
            NOOP,
        ]
        .map(ScriptedLlm::text);
        let (core, llm, _dir) = testutil::core(script.into(), 200_000);
        let b = bot(&core);
        assert_eq!(add(&core, b.id, "pinned", "Likes green tea"), 1);
        bots::send_user_message(&core, b.id, "hello".into()).unwrap();
        // The turn, its action check and its update pass, which runs in the background.
        eventually(|| llm.seen.lock().unwrap().len() >= 3).await;
        let epoch = thread::epoch(&core, b.thread_id).unwrap();
        let r = bots::consolidate(&core, b.id).await.unwrap();
        assert_eq!(r.rewritten, 1);
        {
            let seen = llm.seen.lock().unwrap();
            assert!(system_text(&seen[2]).starts_with("You maintain"));
            assert!(system_text(&seen[3]).starts_with("You consolidate"));
        }
        bots::send_user_message(&core, b.id, "again".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 5).await;
        let next = llm.seen.lock().unwrap()[4].clone();
        assert!(system_text(&next).contains("Likes sencha"));
        assert_eq!(thread::epoch(&core, b.thread_id).unwrap(), epoch);
    }

    /// What the bot keeps about speakers is consolidated apart (design-multi-speaker 4.6): its own call, without
    /// USER.md, which it cannot rewrite; the main call sees none of it, and a merge stays within one speaker.
    #[tokio::test]
    async fn speaker_memory_is_consolidated_apart_from_user_md() {
        // Fresh DB: the memories below get ids 1..=3 (asserted), so the reply can be scripted up front.
        let speaker_ops = serde_json::json!({"ops": [
            {"op": "merge", "ids": [2, 3], "text": "call them arx-chan; they like tea"},
            {"op": "merge", "ids": [2, 1], "text": "across sections"},
            {"op": "user_rewrite", "text": "- arx-chan"},
        ]});
        let (core, llm, _dir) = testutil::core(
            vec![
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text(&speaker_ops.to_string()),
            ],
            200_000,
        );
        let b = bot(&core);
        persona::write_user(&core, "- Name: Naoto\n").await.unwrap();
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO speakers(id, platform, external_id, name, created_at, last_seen_at) VALUES (7, 'discord', '70', 'arx', 0, 0)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let about = crate::channel::speaker_scope(7);
        let put = |scope, text: &str| {
            memory::add(&core, scope, &NewMemory::new("pinned", text, "user")).unwrap()
        };
        let ids = [
            put(crate::bots::scope(b.id), "Likes green tea"),
            put(about, "call them arx-chan"),
            put(about, "arx likes tea"),
        ];
        assert_eq!(ids, [1, 2, 3]);
        let report = run(&core, b.id).await.unwrap();
        assert_eq!(
            (report.merged, report.rejected, report.user_md),
            (1, 2, false)
        );
        assert_eq!(persona::read_user(&core), "- Name: Naoto\n");
        let seen = llm.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        let prompt = |c: &Context| thread::visible_text(c.messages.last().unwrap());
        assert!(prompt(&seen[0]).contains("Likes green tea") && !prompt(&seen[0]).contains("arx"));
        assert!(
            prompt(&seen[1]).contains("# Speaker s7 (arx) memories")
                && !prompt(&seen[1]).contains("Naoto")
                && !system_text(&seen[1]).contains("USER.md"),
            "{}",
            prompt(&seen[1])
        );
        assert_eq!(
            memory::get(&core, 2).unwrap().text,
            "call them arx-chan; they like tea"
        );
        assert_eq!(memory::get(&core, 1).unwrap().text, "Likes green tea");
    }
}
