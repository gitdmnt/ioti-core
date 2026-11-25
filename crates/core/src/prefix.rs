//! OWNER: CoreBots. Frozen system prefix per (thread, compaction epoch).
//!
//! Section names match the stats sections (`system`, `memory`, `history`) so `cache_break` can name them.

use std::collections::BTreeMap;
use std::path::Path;

use router::{CacheTtl, SystemBlock, ToolDef};
use rusqlite::{OptionalExtension, params};

use crate::Core;
use crate::bots::Bot;
use crate::memory;
use crate::tasks::Task;
use crate::thread;

#[derive(Clone, Debug, PartialEq)]
pub struct Prefix {
    pub blocks: Vec<SystemBlock>,
    /// section name -> hash of its block text
    pub hashes: BTreeMap<String, String>,
}

/// Stable 64-bit FNV-1a, hex. Stored hashes are compared across app versions, so no `DefaultHasher`.
pub fn hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub fn tools_hash(tools: &[ToolDef]) -> String {
    hash(&serde_json::to_string(tools).unwrap_or_default())
}

/// The frozen prefix for the thread's current epoch. On the first request of an epoch `render` produces
/// (section, text) pairs; empty sections are skipped and the last block gets a Long cache breakpoint.
pub fn frozen(
    core: &Core,
    thread_id: i64,
    render: impl FnOnce() -> anyhow::Result<Vec<(String, String)>>,
) -> anyhow::Result<Prefix> {
    let epoch = thread::epoch(core, thread_id)?;
    if let Some(p) = load(core, thread_id, Some(epoch))? {
        return Ok(p);
    }
    let sections: Vec<(String, String)> = render()?
        .into_iter()
        .filter(|(_, t)| !t.trim().is_empty())
        .collect();
    let mut blocks: Vec<SystemBlock> = sections
        .iter()
        .map(|(_, t)| SystemBlock {
            text: t.clone(),
            cache: None,
        })
        .collect();
    if let Some(last) = blocks.last_mut() {
        last.cache = Some(CacheTtl::Long);
    }
    let hashes: BTreeMap<String, String> = sections
        .iter()
        .map(|(name, t)| (name.clone(), hash(t)))
        .collect();
    let (b, h) = (
        serde_json::to_string(&blocks)?,
        serde_json::to_string(&hashes)?,
    );
    core.db.with(|c| {
        c.execute(
            "INSERT INTO prefix_snapshots(thread_id, epoch, blocks, hashes) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(thread_id) DO UPDATE SET epoch = excluded.epoch, blocks = excluded.blocks, hashes = excluded.hashes",
            params![thread_id, epoch, b, h],
        )?;
        Ok(())
    })?;
    Ok(Prefix { blocks, hashes })
}

/// The stored snapshot (any epoch when `epoch` is None).
pub fn load(core: &Core, thread_id: i64, epoch: Option<i64>) -> anyhow::Result<Option<Prefix>> {
    let row: Option<(i64, String, String)> = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT epoch, blocks, hashes FROM prefix_snapshots WHERE thread_id = ?1",
            [thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
    })?;
    match row {
        Some((e, blocks, hashes)) if epoch.is_none_or(|want| want == e) => Ok(Some(Prefix {
            blocks: serde_json::from_str(&blocks)?,
            hashes: serde_json::from_str(&hashes)?,
        })),
        _ => Ok(None),
    }
}

/// Bot prefix: role prompt, memory (profile, relevant log, led projects), and the epoch's summary.
pub fn for_bot(core: &Core, bot: &Bot) -> anyhow::Result<Prefix> {
    frozen(core, bot.thread_id, || {
        let (summary, live) = thread::load_live(core, bot.thread_id)?;
        // Relevance query: the most recent user text in the live thread.
        let query = live
            .iter()
            .rev()
            .find(|m| matches!(m, router::Message::User { .. }))
            .map(thread::visible_text)
            .unwrap_or_default();
        Ok(vec![
            ("system".into(), role_prompt(bot)),
            ("memory".into(), render_bot_memory(core, bot.id, &query)?),
            (
                "history".into(),
                summary
                    .map(|s| format!("# Summary of the conversation so far\n\n{s}"))
                    .unwrap_or_default(),
            ),
        ])
    })
}

fn role_prompt(bot: &Bot) -> String {
    let mut s = format!("You are {}", bot.name);
    if !bot.title.is_empty() {
        s.push_str(&format!(", {}", bot.title));
    }
    s.push_str(
        ".\nYou are a persistent assistant: this conversation never resets. Older turns are summarized and \
         long-term memories are kept: pinned ones are shown below in full, indexed ones as an index of titles \
         (read one with `memory_get`), and all of them are searchable with `memory_search`. \
         Your replies stream directly to the user's chat.\n\
         Messages wrapped in <system-input> come from routines, project workers or your tasks, not from the user.\n\n\
         # How you work\n\n",
    );
    if bot.tools_tasks_only {
        s.push_str(
            "You are the user's interface and a task manager. You have no file or shell tools: delegate any \
             multi-step work (code, files, shell, research) to a sub-agent",
        );
    } else {
        s.push_str(
            "You are the user's interface and a task manager. Your coding tools (file/shell, as listed in \
             your tool definitions) work in your own workspace; use them for quick checks and small edits. Delegate larger multi-step work (code changes, \
             research, anything in a project's repository) to a sub-agent",
        );
    }
    s.push_str(
        " with `task_create`, giving a clear title and a \
         self-contained instruction (goal, context, constraints, what to report); set `project_id` to work in a \
         project's repository. Track tasks with `task_list`/`task_get`, steer them with `task_message`, stop them \
         with `task_cancel`. Task reports arrive as <system-input>: relay the outcome briefly. Tasks write \
         user-facing findings and decisions into reports (`report_to_user`) themselves; then you only get a \
         one-line pointer, and the user reads the report in the Reports tab, so do not repeat it. When you need a \
         decision yourself, do not ask in prose: put it in a report (an explanation first, then one decision item \
         per choice with options and your recommendation), appending to an open report on a related topic. You \
         may consolidate overlapping open reports into one and dismiss the rest. Answers arrive later as \
         <system-input>. Keep replies short; answer simple conversational questions directly.",
    );
    if !bot.role_prompt.trim().is_empty() {
        s.push_str("\n\n# Role\n\n");
        s.push_str(bot.role_prompt.trim());
    }
    s
}

/// Sub-agent prefix: whom it works for and how to report, the owner's role, and the epoch's summary.
pub fn for_task(core: &Core, bot: &Bot, task: &Task, cwd: &Path) -> anyhow::Result<Prefix> {
    frozen(core, task.thread_id, || {
        let (summary, _) = thread::load_live(core, task.thread_id)?;
        let name = &bot.name;
        let mut s = format!(
            "You are a sub-agent of {name}, working on task #{} \"{}\". {name} delegated this task to you; \
             work only on it. Your working directory is {}.\n\
             Messages in this thread come from {name} or directly from the user; follow the latest instruction.\n\
             Report progress with `task_progress` at meaningful milestones (a short note, optionally a percent).\n\
             Your final message is the task result {name} reads: keep it concise (outcome, changed files, open \
             questions).\n\
             Put findings the user should read and every decision only the user can make into a report with \
             `report_to_user` instead of prose: call `list` first and append to an open report on a related topic, \
             else create one (explain the situation, then one decision item per choice with options and your \
             recommendation). When you wrote a report, {name} only gets a pointer to it, so your final message can \
             stay short. Answers come back to you as <system-input> (this task is reopened if it has finished); \
             continue with what you can do meanwhile, or end your turn if nothing is left.",
            task.id,
            task.title,
            cwd.display()
        );
        if !bot.role_prompt.trim().is_empty() {
            s.push_str(&format!("\n\n# {name}'s role (context)\n\n"));
            s.push_str(bot.role_prompt.trim());
        }
        Ok(vec![
            ("system".into(), s),
            (
                "history".into(),
                summary
                    .map(|s| format!("# Summary of the work so far\n\n{s}"))
                    .unwrap_or_default(),
            ),
        ])
    })
}

fn render_bot_memory(core: &Core, bot_id: i64, query: &str) -> anyhow::Result<String> {
    memory::render_bot(core, bot_id, query, &memory::budget(core))
}
