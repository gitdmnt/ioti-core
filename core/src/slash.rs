//! OWNER: Skills. Slash commands at the start of a message (design-skills 5.5), after omp: `/skill:<name> [args]`
//! loads a skill into the turn, and a few built-in commands run an IOTI function instead of starting a turn.
//! The app and Discord send the same text, so both go through here: the app's candidate list (`entries`), the
//! parse (`parse`), the skill text the turn gets (`expand`) and the built-in commands (`run`).
//!
//! In a channel (design-multi-speaker 5.3) only the owner's message is a command or invokes a skill
//! (`run_in_channel`, `expand_in_channel`); anyone else's `/compact` or `/skill:x` is a message like any other.

use std::sync::Arc;

use ioti_router::Content;
use serde::Serialize;

use crate::i18n::{Lang, Msg};
use crate::scopes::ScopeRef;
use crate::skills::{self, Resolved, View};
use crate::{Core, bots, consolidate};

/// `/skill:<name>`, the form the candidate list inserts (omp). A bare `/<name>` works too when no built-in
/// command has that name (Claude Code).
pub const SKILL_PREFIX: &str = "skill:";

/// Built-in commands: the omp commands IOTI has a function for. The app shows them in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Builtin {
    /// `/compact [focus]`: compaction now (`compaction::compact`), then consolidation as after an automatic one.
    Compact,
    /// `/memory sync`: memory consolidation now (the "consolidate now" button).
    MemorySync,
    /// `/settings`, `/stats`, `/usage`: open a screen of the app (`usage` = the providers tab of the stats).
    Settings,
    Stats,
    Usage,
    /// `/tool [<scope_kind> [<scope_id>]] [add|remove <name>… | reset]`: shows or changes a scope's tool list
    /// (design-crate-split 5.4.4).
    Tool,
}

impl Builtin {
    pub const ALL: [Builtin; 6] = [
        Builtin::Compact,
        Builtin::MemorySync,
        Builtin::Settings,
        Builtin::Stats,
        Builtin::Usage,
        Builtin::Tool,
    ];

    /// What follows the `/`; a space separates a subcommand (omp's `/memory sync`).
    pub fn name(self) -> &'static str {
        match self {
            Builtin::Compact => "compact",
            Builtin::MemorySync => "memory sync",
            Builtin::Settings => "settings",
            Builtin::Stats => "stats",
            Builtin::Usage => "usage",
            Builtin::Tool => "tool",
        }
    }

    /// Takes text after the name.
    pub fn takes_args(self) -> bool {
        matches!(self, Builtin::Compact | Builtin::Tool)
    }

    /// Opens a screen: nothing to do from Discord.
    pub fn app_only(self) -> bool {
        matches!(self, Builtin::Settings | Builtin::Stats | Builtin::Usage)
    }
}

/// What a message starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    Builtin(Builtin, &'a str),
    /// A skill: its name and the text after it.
    Skill(&'a str, &'a str),
}

/// The name after a leading `/` (up to the first whitespace) and the rest, trimmed.
pub fn split(text: &str) -> Option<(&str, &str)> {
    let t = text.trim_start();
    let rest = t.strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        return None;
    }
    Some((name, rest[end..].trim()))
}

/// The built-in command `text` starts with (bots only: tasks have none).
pub fn builtin(text: &str) -> Option<(Builtin, &str)> {
    let (name, rest) = split(text)?;
    Builtin::ALL.into_iter().find_map(|b| {
        let (head, sub) = b.name().split_once(' ').unwrap_or((b.name(), ""));
        if name != head {
            return None;
        }
        let args = if sub.is_empty() {
            rest
        } else {
            let (word, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if word != sub {
                return None;
            }
            after.trim()
        };
        (b.takes_args() || args.is_empty()).then_some((b, args))
    })
}

/// What `text` invokes. `/skill:<name>` is always a skill (an unknown one fails at `expand`); a bare `/<name>` is
/// a built-in command (with `builtins`), else a skill `view` sees under that name and the user has not switched
/// off, else plain text.
pub fn parse<'a>(
    skills: &[skills::Skill],
    view: View,
    text: &'a str,
    builtins: bool,
) -> Option<Command<'a>> {
    let (name, args) = split(text)?;
    if let Some(skill) = name.strip_prefix(SKILL_PREFIX) {
        return (!skill.is_empty()).then_some(Command::Skill(skill, args));
    }
    if builtins && let Some((b, args)) = builtin(text) {
        return Some(Command::Builtin(b, args));
    }
    skills::resolve(skills, view)
        .iter()
        .any(|r| r.shadowed_by.is_none() && !r.skill.disabled && r.skill.name == name)
        .then_some(Command::Skill(name, args))
}

/// `parse` against the skills in the database.
pub fn parse_in<'a>(core: &Core, view: View, text: &'a str, builtins: bool) -> Option<Command<'a>> {
    split(text)?;
    let all = core.db.with(|c| skills::list(c)).unwrap_or_default();
    parse(&all, view, text, builtins)
}

pub const SKILL_OPEN: &str = "<skill-invocation name=\"";
pub const SKILL_CLOSE: &str = "</skill-invocation>";

/// The text the turn gets for a skill invocation (omp's user-invocation template): the skill as the `skill` tool
/// returns it (which counts the read), between tags the transcript folds away, then the message as typed, so
/// the arguments come after the instructions. Err: no such skill, or it is switched off.
pub fn expand(
    core: &Core,
    view: View,
    thread_id: Option<i64>,
    name: &str,
    typed: &str,
) -> Result<String, String> {
    let body = skills::read(core, view, thread_id, name, None)?;
    Ok(format!(
        "{SKILL_OPEN}{name}\">\n[IMPORTANT: The user invoked the \"{name}\" skill; follow its instructions for the message \
         after this block. Full skill below.]\n\n{}\n\n---\n\nResolve relative paths in this skill (e.g. `scripts/foo.sh`, \
         `templates/config.yaml`) against its directory; read its other files with `skill` (`file`), and run its scripts \
         with `bash` when it says so.\n{SKILL_CLOSE}\n\n{}",
        body.trim_end(),
        typed.trim()
    ))
}

/// Every text of `content` that invokes a skill gets the skill in front of it (a Discord batch can hold several).
pub fn expand_content(
    core: &Core,
    view: View,
    thread_id: Option<i64>,
    content: Vec<Content>,
) -> Result<Vec<Content>, String> {
    content
        .into_iter()
        .map(|c| match c {
            Content::Text { text } => match parse_in(core, view, &text, false) {
                Some(Command::Skill(name, _)) => Ok(Content::Text {
                    text: expand(core, view, thread_id, name, &text)?,
                }),
                _ => Ok(Content::Text { text }),
            },
            other => Ok(other),
        })
        .collect()
}

/// One candidate of the app's list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    /// What follows the `/` (`skill:<name>` for a skill).
    pub name: String,
    /// Set for a built-in command; the app words its description.
    pub builtin: Option<Builtin>,
    /// A skill's description.
    pub description: String,
    /// Takes text after the name (every skill does: omp passes it on).
    pub takes_args: bool,
}

/// The candidates for `view`: the built-in commands (with `builtins`), then the skills by name. A skill that
/// loses its name to a stronger one, or that the user switched off, is left out; a `hide` skill is in (it is
/// only kept off the prompt's list: calling it by name is what it is for).
pub fn entries(skills: &[skills::Skill], view: View, builtins: bool) -> Vec<Entry> {
    let mut out: Vec<Entry> = if builtins {
        Builtin::ALL
            .into_iter()
            // ponytail: the app has no words for `/tool` in its list yet (S8 of design-crate-split 7 adds them).
            .filter(|b| *b != Builtin::Tool)
            .map(|b| Entry {
                name: b.name().into(),
                builtin: Some(b),
                description: String::new(),
                takes_args: b.takes_args(),
            })
            .collect()
    } else {
        Vec::new()
    };
    out.extend(
        skills::resolve(skills, view)
            .into_iter()
            .filter(|r: &Resolved| r.shadowed_by.is_none() && !r.skill.disabled)
            .map(|r| Entry {
                name: format!("{SKILL_PREFIX}{}", r.skill.name),
                builtin: None,
                description: r.skill.description.clone(),
                takes_args: true,
            }),
    );
    out
}

/// What a built-in command did.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Done {
    Compacted,
    /// The conversation had nothing to summarize.
    NothingToCompact,
    Consolidated {
        report: consolidate::Report,
    },
    /// The app opens this screen.
    Open {
        builtin: Builtin,
    },
    /// `/tool`'s answer.
    Tool {
        text: String,
    },
}

/// Where a built-in command runs (design-crate-split 5.4.5): the host or the entrance fills it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandCx {
    /// The conversation it was typed in.
    pub thread_id: i64,
    /// Whether the owner wrote it.
    pub owner: bool,
    /// Where `/tool` without a scope goes.
    pub default_scope: ScopeRef,
}

impl CommandCx {
    /// The owner's command in the conversation on `thread_id`, `/tool` going to that thread.
    pub fn owner_in(thread_id: i64) -> Self {
        Self {
            thread_id,
            owner: true,
            default_scope: ScopeRef::new(crate::scopes::THREAD, thread_id),
        }
    }
}

/// Runs a built-in command in `cx`'s conversation. Compaction and consolidation wait behind the running turn.
pub async fn run(core: &Arc<Core>, cx: &CommandCx, b: Builtin, args: &str) -> anyhow::Result<Done> {
    Ok(match b {
        Builtin::Compact => {
            let focus = (!args.trim().is_empty()).then(|| args.trim().to_string());
            if bots::compact_thread(core, cx.thread_id, focus).await? {
                Done::Compacted
            } else {
                Done::NothingToCompact
            }
        }
        Builtin::MemorySync => {
            let bot_id = crate::thread::conversation(core, cx.thread_id)?
                .ok_or_else(|| anyhow::anyhow!("thread {} is no conversation", cx.thread_id))?
                .bot_id;
            Done::Consolidated {
                report: bots::consolidate(core, bot_id).await?,
            }
        }
        Builtin::Settings | Builtin::Stats | Builtin::Usage => Done::Open { builtin: b },
        Builtin::Tool => Done::Tool {
            text: tool::run(core, cx, args, crate::i18n::lang(core)).await?,
        },
    })
}

/// A message typed to the bot in the app: a built-in command runs (`Some`) in the bot's default conversation, `/tool`
/// going to its thread, and anything else goes to the conversation, with the skill it invokes
/// (`bots::send_user_message`). Discord does the same in `discord::take`.
pub async fn submit(core: &Arc<Core>, bot_id: i64, text: String) -> anyhow::Result<Option<Done>> {
    if let Some((b, args)) = builtin(&text) {
        let bot = bots::get(core, bot_id)?;
        return run(core, &CommandCx::owner_in(bot.thread_id), b, args)
            .await
            .map(Some);
    }
    bots::send_user_message(core, bot_id, text)?;
    Ok(None)
}

/// A message in a channel to the conversation `cx.thread_id`: the owner's built-in command runs there (`/compact`
/// compacts that conversation, `/memory sync` consolidates the bot's memory) and `Some` is its result. None, and the
/// message goes to the conversation, when it is no built-in command or someone else wrote it: they cannot make the
/// bot run anything.
pub async fn run_in_channel(
    core: &Arc<Core>,
    cx: &CommandCx,
    text: &str,
) -> Option<anyhow::Result<Done>> {
    let (b, args) = builtin(text).filter(|_| cx.owner)?;
    Some(run(core, cx, b, args).await)
}

/// The text one message in a channel gives the turn, before its mark (`channel::mark`): the owner's skill
/// invocation gets the skill the bot sees (`bots::skill_view`); anyone else's text stays as typed. Err: the
/// owner's skill is not there or switched off.
pub fn expand_in_channel(
    core: &Core,
    conv: &crate::thread::Conversation,
    owner: bool,
    text: &str,
) -> Result<String, String> {
    let view = bots::skill_view(conv.bot_id);
    match parse_in(core, view, text, false) {
        Some(Command::Skill(name, _)) if owner => {
            expand(core, view, Some(conv.thread_id), name, text)
        }
        _ => Ok(text.to_string()),
    }
}

/// The answer to a built-in command in Discord.
pub fn done_text(done: &Done, lang: Lang) -> String {
    match done {
        Done::Compacted => Msg::SlashCompacted.text(lang),
        Done::NothingToCompact => Msg::SlashNothingToCompact.text(lang),
        Done::Consolidated { report } => Msg::SlashConsolidated {
            merged: report.merged,
            rewritten: report.rewritten,
            demoted: report.demoted,
            promoted: report.promoted,
        }
        .text(lang),
        Done::Open { builtin } => Msg::SlashAppOnly {
            name: builtin.name(),
        }
        .text(lang),
        Done::Tool { text } => text.clone(),
    }
}

mod tool;

#[cfg(test)]
mod tests;
