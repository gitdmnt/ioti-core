//! OWNER: CoreBots. Memory consolidation (M10 P2): one LLM pass per conversation's own memory that keeps pinned
//! memory small.
//!
//! A pass is for the memory a conversation sees (design-crate-split 5.6.3): its own (`memory::own_scope`, the bot's
//! in the ioti app) and the other scopes it sees but the shared one (the projects the bot leads), with what is kept
//! about people in a call of its own. It sees USER.md (and may rewrite it to drop what memories already say, take in
//! user facts found in memories, or tidy it under its size cap), the pinned and indexed memories of those scopes, the
//! stale ones, recently expired ones and search memories related to them, and may merge, rewrite, retitle, demote,
//! promote or expire them. It never hard-deletes: merged-away memories are demoted to `search` with a
//! `merged into #id` title. Every run leaves one `search` memory (`source = consolidation`) in the own memory,
//! describing what it did.
//!
//! When it runs (serialized with the update pass and compaction of every conversation with the same own memory,
//! see `bots.rs`):
//! - right after a compaction, before the new epoch's prefix is rendered;
//! - when those conversations have been idle for an hour and pinned memory is over 80% of its budget (`due`); the
//!   provider cache is cold then, so re-rendering the prefix costs nothing;
//! - on request (`bots::consolidate`, the "consolidate now" button).

use std::collections::{HashMap, HashSet};

use ioti_router::{Context, Message, Model, SystemBlock};
use serde::{Deserialize, Serialize};

use crate::agent::{self, Attribution};
use crate::memory::{self, Memory, NewMemory, Patch, Scope};
use crate::tools::Turn;
use crate::{Core, TurnSetup, now_ms, persona, stats, thread};

/// Idle time after which conversations over their budget consolidate.
pub const IDLE_MS: i64 = 60 * 60 * 1000;
/// Pinned usage (share of its budget) above which idle conversations consolidate.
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

/// Model and effort for the pass: the `smol` role of the conversation's setup (which falls back to its `default`
/// role). The setting `memory_model` ("provider/id") overrides the model only.
pub fn model(
    core: &Core,
    setup: &TurnSetup,
) -> anyhow::Result<(Model, Option<ioti_router::Effort>)> {
    let smol =
        crate::roles::resolve_in(&setup.roles, crate::roles::SMOL, &setup.model, setup.effort)?;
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

/// What the pass of a conversation is for: its own memory and the rest of what it sees but the shared memory (when
/// it is not the own one) and the people (`main`), and what is kept about people (`speakers`), each with the
/// heading of its section.
pub(crate) struct Scopes {
    pub own: Scope,
    pub main: Vec<(Scope, String)>,
    pub speakers: Vec<(Scope, String)>,
}

/// The turn the memory of the conversation on `thread_id` is seen in.
fn turn_of(thread_id: i64) -> Turn<'static> {
    Turn {
        thread_id,
        channel: None,
        speakers: &[],
    }
}

/// The scopes the conversation on `thread_id` sees for its memory, in section order (in the ioti app: the bot, the
/// projects it leads, most recently active first, then the speakers). A section's heading is its kind (`Bot`) for
/// the own memory, else the kind and the label (`Project ioti-core`, `Speaker s7 (arx)`).
pub(crate) fn scopes(core: &Core, thread_id: i64) -> anyhow::Result<Scopes> {
    let turn = turn_of(thread_id);
    let own = memory::own_scope(core, &turn)?
        .ok_or_else(|| anyhow::anyhow!("thread {thread_id} sees no memory of its own"))?;
    let mut out = Scopes {
        own,
        main: Vec::new(),
        speakers: Vec::new(),
    };
    for (scope, seen) in crate::scopes::visible(core, &turn, crate::scopes::Use::Memory)? {
        let mut kind = scope.kind.to_string();
        kind[..1].make_ascii_uppercase();
        let heading = match scope == own {
            true => kind,
            false => format!("{kind} {}", seen.label),
        };
        match scope.kind {
            _ if scope == own => out.main.insert(0, (scope, heading)),
            crate::scopes::ALL => {}
            crate::channel::SPEAKER => out.speakers.push((scope, heading)),
            _ => out.main.push((scope, heading)),
        }
    }
    Ok(out)
}

fn over_budget(core: &Core, thread_id: i64) -> anyhow::Result<bool> {
    let s = scopes(core, thread_id)?;
    for (scope, _) in s.main.iter().chain(&s.speakers) {
        let (used, cap) = pinned_usage(core, *scope)?;
        if used as f64 > cap as f64 * OVER_AT {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Last activity in `threads` (ms), if any: the conversations that share the memory (design-thread-unification
/// 2.3, 16).
pub(crate) fn last_activity(core: &Core, threads: &[i64]) -> anyhow::Result<Option<i64>> {
    let ids = serde_json::to_string(threads)?;
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT MAX(created_at) FROM events WHERE thread_id IN (SELECT value FROM json_each(?1))",
            [ids],
            |r| r.get(0),
        )?)
    })
}

/// Time of the last finished pass, from its log memory in `own`.
fn last_run(core: &Core, own: Scope) -> anyhow::Result<Option<i64>> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT MAX(created_at) FROM memories WHERE scope_kind = ?1 AND scope_id = ?2 AND source = 'consolidation'",
            rusqlite::params![own.kind, own.id],
            |r| r.get(0),
        )?)
    })
}

/// Whether an idle pass of the conversation on `thread_id` should run at `now`, `activity` being the last activity
/// of the conversations that share its memory (`last_activity`). It runs when they have been idle for an hour and
/// the pinned memory is over 80% of its budget, after new activity since the last pass (rerunning on unchanged
/// input would change nothing), or an hour after a pass that failed. `last_attempt` is the last attempt this
/// process made (failed passes leave no log memory).
pub fn due(
    core: &Core,
    thread_id: i64,
    activity: Option<i64>,
    now: i64,
    last_attempt: Option<i64>,
) -> anyhow::Result<bool> {
    if activity.is_some_and(|a| now - a < IDLE_MS) {
        return Ok(false);
    }
    let run = last_run(core, scopes(core, thread_id)?.own)?;
    let failed = last_attempt.is_some_and(|a| run.is_none_or(|r| r < a));
    let last = last_attempt.max(run);
    Ok(over_budget(core, thread_id)?
        && last.is_none_or(|l| activity.is_some_and(|a| a > l) || (failed && now - l >= IDLE_MS)))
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

/// Appends the section of `scope` to `prompt` (and its memories to `shown`); a section other than the own memory
/// (`own`) with no pinned or indexed memory is left out.
#[allow(clippy::too_many_arguments)]
fn section(
    core: &Core,
    own: Scope,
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
    if scope != own && pinned.is_empty() && indexed.is_empty() {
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

/// Runs one pass for the conversation on `thread_id`, set up as `setup`, now. Not serialized: the runtime calls it
/// through the conversation's queue (`bots::consolidate`).
pub async fn run(core: &Core, thread_id: i64, setup: &TurnSetup) -> anyhow::Result<Report> {
    let (model, effort) = model(core, setup)?;
    let Scopes {
        own,
        main,
        speakers,
    } = scopes(core, thread_id)?;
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

    for (scope, label) in main {
        section(
            core,
            own,
            scope,
            &label,
            &mut prompt,
            &mut shown,
            &mut clipped,
            &mut titles,
        )?;
    }

    // Search memories: stale or recently expired ones first, then those related to the shown titles.
    let scope = own;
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
        ask(core, own, &model, effort, PROMPT, prompt).await?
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
    for (scope, label) in speakers {
        section(
            core,
            own,
            scope,
            &label,
            &mut prompt,
            &mut shown,
            &mut clipped,
            &mut Vec::new(),
        )?;
    }
    if !shown.is_empty() {
        for op in ask(core, own, &model, effort, CHANNEL_PROMPT, prompt).await? {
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
    let change = persona::apply_user_ops(core, own, &model, effort, &user_ops).await?;
    report.rejected += change.rejected;
    report.user_md = change.changed;
    if change.changed {
        log.push("rewrote USER.md".into());
    } else {
        match persona::tidy_if_over(core, own, &model, effort).await {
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
    if let Err(e) = stats::record_memory_op(
        core,
        crate::bots::scope_bot(own),
        "consolidate",
        None,
        applied as i64,
    ) {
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
    Ok(report)
}

async fn ask(
    core: &Core,
    own: Scope,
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
        scope: Some(own),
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

    /// A memory in the own memory of a core-only test's conversation (the shared one: core registers no other kind
    /// shown in the prompt).
    fn put(core: &Core, visibility: &str, text: &str) -> i64 {
        memory::add(core, Scope::ALL, &NewMemory::new(visibility, text, "user")).unwrap()
    }

    /// A conversation of a core-only test and its setup.
    fn conversation(core: &Core) -> (i64, TurnSetup) {
        (
            testutil::conversation(core),
            testutil::turn_setup(&core.data_dir),
        )
    }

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
        let (core, llm, _dir) = testutil::core_only(
            vec![
                ScriptedLlm::text(&reply.to_string()),
                ScriptedLlm::text(NOOP),
            ],
            200_000,
        );
        let (t, setup) = conversation(&core);
        let ids = [
            put(&core, "pinned", "Likes green tea"),
            put(&core, "pinned", "Drinks green tea every morning"),
            put(
                &core,
                "indexed",
                "Kickoff meeting on Monday with the design team",
            ),
            put(&core, "indexed", "Was planning a trip to Kyoto"),
            put(&core, "search", "Old tea shop list"),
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
        let before = memory::list(&core, Scope::ALL, None).unwrap().len();

        let r = run(&core, t, &setup).await.unwrap();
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

        let all = memory::list(&core, Scope::ALL, None).unwrap();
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

        // The log of a past run is not fed back to the next one.
        run(&core, t, &setup).await.unwrap();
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
        let (core, llm, _dir) = testutil::core_only(
            vec![
                ScriptedLlm::text(&reply.to_string()),
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text("- Writes in Japanese"),
            ],
            200_000,
        );
        let (t, setup) = conversation(&core);
        persona::write_user(&core, "- Writes in Japanese\n")
            .await
            .unwrap();
        assert_eq!(put(&core, "pinned", "The user writes in Japanese"), 1);
        assert_eq!(put(&core, "pinned", "The user dislikes left borders"), 2);
        put(&core, "pinned", "Repo lives in ~/programs/x");

        let r = run(&core, t, &setup).await.unwrap();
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
        let r = run(&core, t, &setup).await.unwrap();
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
    async fn model_setting_overrides_the_setups_model() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let (_, mut setup) = conversation(&core);
        assert_eq!(model(&core, &setup).unwrap().0.id, "m");
        core.db
            .set_setting("memory_model", &serde_json::json!("nope/x"))
            .unwrap();
        let e = model(&core, &setup).unwrap_err().to_string();
        assert!(e.contains("nope/x") && e.contains("memory_model"), "{e}");
        // The smol role's effort applies even when memory_model overrides the model.
        setup.roles = serde_json::from_value(
            serde_json::json!({"smol": {"model": "nope/y", "effort": "low"}}),
        )
        .unwrap();
        core.db
            .set_setting("memory_model", &serde_json::json!("test/m"))
            .unwrap();
        let (m, effort) = model(&core, &setup).unwrap();
        assert_eq!(
            (m.id.as_str(), effort),
            ("m", Some(ioti_router::Effort::Low))
        );
        let opts = crate::roles::background_opts(500, effort);
        assert_eq!(opts.max_tokens, Some(500 + 4_096));
        assert_eq!(opts.reasoning, Some(ioti_router::Effort::Low));
    }

    /// Idle and over budget: once per new activity, and an hour after a failed pass.
    #[tokio::test]
    async fn due_when_idle_and_over_budget() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let (t, _) = conversation(&core);
        let activity = || last_activity(&core, &[t]).unwrap();
        let now = now_ms();
        assert!(
            !due(&core, t, activity(), now, None).unwrap(),
            "nothing to do"
        );
        core.db
            .set_setting("memory_budget_pinned", &serde_json::json!(10))
            .unwrap();
        put(&core, "pinned", &"long fact ".repeat(10));
        assert!(due(&core, t, activity(), now, None).unwrap());

        thread::append_input(
            &core,
            t,
            &Message::User {
                content: vec![ioti_router::Content::Text { text: "hi".into() }],
                timestamp: 0,
            },
            "human",
        )
        .unwrap();
        assert!(
            !due(&core, t, activity(), now_ms(), None).unwrap(),
            "not idle"
        );
        let later = now_ms() + IDLE_MS;
        assert!(due(&core, t, activity(), later, None).unwrap());
        assert!(
            due(&core, t, activity(), later, Some(now - IDLE_MS)).unwrap(),
            "activity since"
        );
        assert!(
            !due(&core, t, activity(), later, Some(later - 1)).unwrap(),
            "no activity since, retried within the hour"
        );
        assert!(
            due(&core, t, activity(), later + IDLE_MS, Some(later)).unwrap(),
            "the failed pass again after an hour"
        );
        // A pass that went through: nothing again until new activity.
        memory::add(
            &core,
            Scope::ALL,
            &NewMemory::new("search", "Memory consolidation", "consolidation"),
        )
        .unwrap();
        assert!(!due(&core, t, activity(), later + 2 * IDLE_MS, None).unwrap());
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
        bots::send_user_message(&core, b.id, "hello".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 5).await;
        eventually(|| memory::get(&core, 1).unwrap().text == "Likes sencha").await;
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
        let (core, llm, _dir) = testutil::core_only(
            vec![
                ScriptedLlm::text(NOOP),
                ScriptedLlm::text(&speaker_ops.to_string()),
            ],
            200_000,
        );
        testutil::speakers(&core, &[7]);
        let (t, setup) = conversation(&core);
        persona::write_user(&core, "- Name: Naoto\n").await.unwrap();
        let about = crate::channel::speaker_scope(7);
        let put = |scope, text: &str| {
            memory::add(&core, scope, &NewMemory::new("pinned", text, "user")).unwrap()
        };
        let ids = [
            put(Scope::ALL, "Likes green tea"),
            put(about, "call them arx-chan"),
            put(about, "arx likes tea"),
        ];
        assert_eq!(ids, [1, 2, 3]);
        let report = run(&core, t, &setup).await.unwrap();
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
            prompt(&seen[1]).contains("# Speaker s7 memories")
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
