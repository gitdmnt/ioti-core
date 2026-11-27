//! skill (read a skill) and skill_manage (write one), design-skills 5.3 and 6.6.

use std::sync::Arc;

use futures::future::BoxFuture;
use router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::skills::{self, Actor, Target, View};

pub const READ: &str = "skill";
pub const MANAGE: &str = "skill_manage";

/// Reads a skill the bot or its task sees.
pub struct Read {
    pub core: Arc<Core>,
    pub view: View,
}

#[derive(Deserialize)]
struct ReadArgs {
    name: String,
    file: Option<String>,
}

fn read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "The skill's name, as in the Skills list of your prompt." },
            "file": { "type": "string", "description": "A supporting file of the skill, relative to its directory (listed when you read the skill). Default: the skill itself." }
        },
        "required": ["name"]
    })
}

impl Tool for Read {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: READ.into(),
            description: "Read a skill: a document on how to do one kind of work. Returns its text, its directory \
                (for scripts you run with `bash`) and its other files. Read the skill that matches your task before you start."
                .into(),
            parameters: read_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ReadArgs = match parse(READ, args, &read_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            match skills::read(
                &self.core,
                self.view,
                Some(cx.thread_id),
                &a.name,
                a.file.as_deref(),
            ) {
                Ok(text) => ToolOutput::text(text),
                Err(e) => ToolOutput::error(e),
            }
        })
    }
}

/// Writes skills, all through the one write path (`skills::write`). For a main bot (`Actor::Bot`), on the
/// user's request: it makes its own skills and global ones and changes the skills it sees. For the review after
/// a task (`Actor::Review`, design-skills 6.4): it makes managed skills and changes the skills that task sees,
/// the repository's through the project's copy of each (7.7). A locked skill is refused to both.
pub struct Manage {
    pub core: Arc<Core>,
    pub actor: Actor,
}

#[derive(Deserialize)]
struct ManageArgs {
    action: String,
    name: String,
    scope: Option<String>,
    description: Option<String>,
    body: Option<String>,
    file: Option<String>,
    old: Option<String>,
    new: Option<String>,
    content: Option<String>,
    distinct_from: Option<String>,
    new_name: Option<String>,
}

/// `review`: the review's tool has no `scope` (the harness decides where a managed skill goes, 6.6).
fn manage_schema(review: bool) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["create", "patch", "rename", "write_file", "remove_file"],
                "description": "create: a new skill. patch: replace `old` with `new` in SKILL.md (or in `file`). rename: give the skill the name `new_name` (its directory, its frontmatter and the places other skills name it follow; the old name keeps leading to it). write_file: add or rewrite `file` (references/<name>.md). remove_file: delete `file`. Read the skill with `skill` first before patch, rename, write_file or remove_file." },
            "name": { "type": "string", "description": "Skill name: lowercase letters, digits and hyphens." },
            "new_name": { "type": "string", "description": "rename only. The new name: lowercase letters, digits and hyphens." },
            "scope": { "type": "string", "enum": ["bot", "global"],
                "description": "create only. `bot` (default): only you and your tasks see it. `global`: every bot sees it. Ask the user when it is not clear." },
            "description": { "type": "string", "description": "create only. One line: what kind of work the skill is for. It is the whole of what the Skills list shows, so say when to use it." },
            "body": { "type": "string", "description": "create only. The skill's text (Markdown): when to use it, the steps, pitfalls, how to check. No frontmatter." },
            "file": { "type": "string", "description": "patch (default SKILL.md), write_file, remove_file: `references/<name>.md`." },
            "old": { "type": "string", "description": "patch: the exact text to replace; it must occur once." },
            "new": { "type": "string", "description": "patch: the replacement." },
            "content": { "type": "string", "description": "write_file: the file's whole text." },
            "distinct_from": { "type": "string", "description": "create only, when it was refused as like another skill: which skill, and how this one is for different work." }
        },
        "required": ["action", "name"]
    });
    if review {
        schema["properties"]
            .as_object_mut()
            .expect("an object")
            .remove("scope");
    }
    schema
}

/// The tool as a task's list carries it: the list is part of the prompt cache key, so it holds `skill_manage`
/// from the start, and the review that follows the task is the one that runs it.
const REVIEW_DESCRIPTION: &str = "Not for your task: this tool is refused while the task runs. It is run by the skill \
    review that the harness may start after the task has ended and reported. There it creates a skill (a document \
    on how to do one kind of work, for later tasks) or changes an existing one (read it with `skill` first).";

impl Manage {
    fn review(&self) -> bool {
        matches!(self.actor, Actor::Review { .. })
    }
}

impl Tool for Manage {
    fn def(&self) -> ToolDef {
        if self.review() {
            return ToolDef {
                name: MANAGE.into(),
                description: REVIEW_DESCRIPTION.into(),
                parameters: manage_schema(true),
            };
        }
        ToolDef {
            name: MANAGE.into(),
            description: "Write skills when the user asks you to keep a way of working: create one (for yourself or \
                for every bot), or change or rename one you see (read it with `skill` first): your own, a global \
                one, or one from the user's other tools (such as `~/.claude/skills`, which those tools read too). \
                Skills the user locked and the skills inside a project's repository are refused; only the user \
                locks and unlocks, in Settings > Skills. A new skill is readable with `skill` at once, and joins \
                the Skills list of your prompt from the next compaction."
                .into(),
            parameters: manage_schema(false),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ManageArgs = match parse(MANAGE, args, &manage_schema(self.review())) {
                Ok(a) => a,
                Err(e) => return e,
            };
            match self.run(a, cx.thread_id) {
                Ok(text) => ToolOutput::text(text),
                Err(e) => ToolOutput::error(format!("{e:#}")),
            }
        })
    }
}

impl Manage {
    fn run(&self, a: ManageArgs, thread_id: i64) -> anyhow::Result<String> {
        let need = |v: &Option<String>, what: &str| {
            v.clone()
                .ok_or_else(|| anyhow::anyhow!("`{what}` is needed for {}", a.action))
        };
        let actor = self.actor;
        let (bot, project) = match actor {
            Actor::Bot(bot) => (bot, None),
            Actor::Review { bot, project, .. } => (bot, project),
            Actor::User => anyhow::bail!("the user writes skills in Settings > Skills"),
            Actor::Curator { .. } => anyhow::bail!("curation writes skills without this tool"),
        };
        let view = View {
            bot: Some(bot),
            project,
            ..Default::default()
        };
        if a.action == "create" {
            let target = match (actor, a.scope.as_deref().unwrap_or("bot")) {
                (Actor::Review { .. }, _) => Target::managed_for(bot, project),
                (_, "bot") => Target::Bot(bot),
                (_, "global") => Target::Shared,
                (_, other) => anyhow::bail!("`scope` is `bot` or `global`, not `{other}`"),
            };
            let s = skills::create(
                &self.core,
                target,
                actor,
                &a.name,
                &need(&a.description, "description")?,
                &need(&a.body, "body")?,
                a.distinct_from.as_deref(),
            )?;
            return Ok(format!(
                "Created the {} skill `{}` in {}. Read it with `skill`; it is in the Skills list from the next compaction.",
                match target {
                    Target::Shared => "global",
                    Target::Bot(_) => "bot",
                    Target::Managed(_) => "managed",
                },
                s.name,
                s.dir
            ));
        }
        let skill = skills::find(&self.core, view, &a.name).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            skills::read_in_epoch(&self.core, thread_id, skill.id)?,
            "read `{}` with `skill` first, so the change is made to the text as it is now",
            skill.name
        );
        let done = match a.action.as_str() {
            "patch" => skills::patch(
                &self.core,
                actor,
                &skill,
                a.file.as_deref(),
                &need(&a.old, "old")?,
                a.new.as_deref().unwrap_or(""),
            )?,
            "write_file" => skills::write_file(
                &self.core,
                actor,
                &skill,
                &need(&a.file, "file")?,
                &need(&a.content, "content")?,
            )?,
            "remove_file" => {
                skills::remove_file(&self.core, actor, &skill, &need(&a.file, "file")?)?
            }
            "rename" => {
                let done =
                    skills::rename(&self.core, actor, &skill, &need(&a.new_name, "new_name")?)?;
                return Ok(format!(
                    "Renamed the skill `{}` to `{}`. `skill` finds it under both names; the Skills list of your prompt shows the new one from the next compaction.",
                    skill.name, done.name
                ));
            }
            other => {
                anyhow::bail!(
                    "unknown action `{other}`: create, patch, rename, write_file or remove_file"
                )
            }
        };
        Ok(format!("Changed the skill `{}`.", done.name))
    }
}
