//! OWNER: CoreBots. Built-in tools (fs, shell, search, web, memory, tasks).

mod fs;
mod hashline;
pub mod image;
pub mod letters;
pub mod lists;
mod memory;
mod projects;
mod registry;
pub(crate) mod reports;
mod routines;
mod search;
pub(crate) mod shell;
mod skills;
mod tasks;
mod web_fetch;
mod web_search;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ioti_router::Model;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};

pub use registry::{MakeTool, Sourced, ToolRegistry, ToolSource, Turn};

/// The `web` crate's environment for a call: credentials and catalog of `core`, settings from its DB,
/// the cache next to the DB file, and the calling thread's model.
fn web_env(core: &Core, model: Option<Model>) -> ioti_web::WebEnv {
    let db = core.db.clone();
    let db_path = core
        .db
        .with(|conn| Ok(conn.path().map(str::to_string)))
        .ok()
        .flatten()
        .filter(|p| !p.is_empty());
    ioti_web::WebEnv {
        auth: core.auth.clone(),
        catalog: core.catalog.clone(),
        settings: Arc::new(move |key| db.setting(key).ok().flatten()),
        cache_dir: db_path
            .as_deref()
            .and_then(|p| Path::new(p).parent())
            .map(Path::to_path_buf),
        model,
    }
}

/// Registers the base tools (design-crate-split 5.2) on `reg`: read, write, edit, grep, glob (confined to
/// `ToolCx::cwd`), `bash` (following the `sandbox` setting), web_search, web_fetch (public addresses only in a
/// channel, `ioti_web::guard`), image_generate, the memory tools over the bot's memories and the projects it leads
/// (described without USER.md in a channel, design-multi-speaker 4.1), skill, skill_manage, the routine tools over
/// the bot's own routines, and the MCP servers assigned to the bot.
pub fn register_base(reg: &ToolRegistry) {
    reg.register("read", make(|_, _| Some(Arc::new(fs::Read))));
    reg.register("write", make(|_, _| Some(Arc::new(fs::Write))));
    reg.register("edit", make(|_, _| Some(Arc::new(fs::Edit))));
    reg.register(
        "bash",
        make(|core, _| Some(Arc::new(shell::ConfiguredBash { core: core.clone() }))),
    );
    reg.register("grep", make(|_, _| Some(Arc::new(search::Grep::default()))));
    reg.register("glob", make(|_, _| Some(Arc::new(search::Glob))));
    reg.register(
        "web_search",
        make(|core, _| Some(Arc::new(web_search::WebSearch::new(core)))),
    );
    reg.register(
        "web_fetch",
        make(|core, turn| {
            Some(Arc::new(web_fetch::WebFetch::new(
                core,
                turn.channel.is_some(),
            )))
        }),
    );
    reg.register(
        image::NAME,
        make(|core, turn| {
            Some(Arc::new(image::ImageGenerate {
                core: core.clone(),
                bot_id: turn.bot_id,
            }))
        }),
    );
    reg.register(
        "memory_search",
        make(|core, turn| {
            memory_tool(
                turn,
                memory::Search {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                },
            )
        }),
    );
    reg.register(
        "memory_get",
        make(|core, turn| {
            memory_tool(
                turn,
                memory::Get {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                },
            )
        }),
    );
    reg.register(
        "memory_add",
        make(|core, turn| memory_tool(turn, memory::Add::new(core, turn))),
    );
    reg.register(
        "memory_update",
        make(|core, turn| {
            memory_tool(
                turn,
                memory::Update {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                },
            )
        }),
    );
    reg.register(
        "memory_remove",
        make(|core, turn| {
            memory_tool(
                turn,
                memory::Remove {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                },
            )
        }),
    );
    reg.register(
        "skill",
        make(|core, turn| {
            let view = crate::skills::View::of_turn(core, turn)
                .inspect_err(|e| tracing::warn!("skill: the turn's skills: {e:#}"))
                .ok()?;
            Some(skill_view_tool(core, view))
        }),
    );
    reg.register(
        "skill_manage",
        make(|core, turn| Some(skill_manage_tool(core, turn.bot_id))),
    );
    for name in routines::NAMES {
        reg.register(
            name,
            make(move |core, turn| {
                Some(Arc::new(routines::Routines {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                    name,
                }))
            }),
        );
    }
    reg.register_source(Arc::new(crate::mcp_config::Servers));
}

/// Registers the ioti app's tools that still live in core (design-crate-split 5.2, until S8 moves them) on `reg`:
/// task_create, task_list, task_get, task_message, task_cancel, task_move, task_merge over the bot's own tasks,
/// report (report cards with answer forms), ask_user (quick forms for what must be asked right away), the project
/// tools, and bot_list and bot_message (letters to the user's other bots).
pub fn register_app(reg: &ToolRegistry) {
    for name in tasks::NAMES {
        reg.register(
            name,
            make(move |core, turn| {
                Some(Arc::new(tasks::Orchestrate {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                    name,
                }))
            }),
        );
    }
    reg.register(
        "report",
        make(|core, turn| {
            Some(Arc::new(reports::BotReport {
                core: core.clone(),
                bot_id: turn.bot_id,
            }))
        }),
    );
    reg.register(
        "ask_user",
        make(|core, turn| {
            Some(Arc::new(reports::AskUser {
                core: core.clone(),
                bot_id: turn.bot_id,
            }))
        }),
    );
    for name in projects::NAMES {
        reg.register(
            name,
            make(move |core, turn| {
                Some(Arc::new(projects::Projects {
                    core: core.clone(),
                    bot_id: turn.bot_id,
                    name,
                }))
            }),
        );
    }
    reg.register(
        "bot_list",
        make(|core, turn| {
            Some(Arc::new(letters::BotList {
                core: core.clone(),
                bot_id: turn.bot_id,
            }))
        }),
    );
    reg.register(
        "bot_message",
        make(|core, turn| {
            Some(Arc::new(letters::BotMessage {
                core: core.clone(),
                bot_id: turn.bot_id,
            }))
        }),
    );
}

/// `f` as a `MakeTool` (a closure passed here gets the signature the trait wants).
fn make(
    f: impl Fn(&Arc<Core>, &Turn<'_>) -> Option<Arc<dyn Tool>> + Send + Sync + 'static,
) -> Arc<dyn MakeTool> {
    Arc::new(f)
}

/// A memory tool as the turn lists it: `memory::InChannel` in a channel.
fn memory_tool<T: Tool + memory::Describe + 'static>(
    turn: &Turn<'_>,
    tool: T,
) -> Option<Arc<dyn Tool>> {
    Some(if turn.channel.is_some() {
        Arc::new(memory::InChannel(tool))
    } else {
        Arc::new(tool)
    })
}

/// `skill`: reads the skills the bot sees, plus the ones of `project` for a task in one.
pub fn skill_tool(core: &Arc<Core>, bot_id: i64, project: Option<i64>) -> Arc<dyn Tool> {
    skill_view_tool(
        core,
        crate::skills::View {
            bot: Some(bot_id),
            project,
        },
    )
}

/// `skill` over the skills of `view`.
pub fn skill_view_tool(core: &Arc<Core>, view: crate::skills::View) -> Arc<dyn Tool> {
    Arc::new(skills::Read {
        core: core.clone(),
        view,
    })
}

/// `skill_manage`: the bot writes its own and the global skills (the bot's own thread only).
pub fn skill_manage_tool(core: &Arc<Core>, bot_id: i64) -> Arc<dyn Tool> {
    Arc::new(skills::Manage {
        core: core.clone(),
        actor: crate::skills::Actor::Bot(bot_id),
    })
}

/// `skill_manage` of the review after `task` (design-skills 6.4): makes managed skills for the task's project
/// (else its bot) and changes the managed ones the task sees.
pub fn review_manage_tool(
    core: &Arc<Core>,
    bot: i64,
    task: i64,
    project: Option<i64>,
) -> Arc<dyn Tool> {
    Arc::new(skills::Manage {
        core: core.clone(),
        actor: crate::skills::Actor::Review { bot, task, project },
    })
}

/// What the review after `task` may run (design-skills 6.4): `skill`, `skill_manage`, `memory_search` and
/// `memory_get`, with the definitions the task's own list has.
pub fn review_tools(
    core: &Arc<Core>,
    bot: i64,
    task: i64,
    project: Option<i64>,
) -> Vec<Arc<dyn Tool>> {
    vec![
        skill_tool(core, bot, project),
        review_manage_tool(core, bot, task, project),
        Arc::new(memory::Search {
            core: core.clone(),
            bot_id: bot,
        }),
        Arc::new(memory::Get {
            core: core.clone(),
            bot_id: bot,
        }),
    ]
}

/// A tool that stays in a thread's list, because the list is part of the prompt cache key, but is not run there:
/// the definition is `inner`'s, a call is answered with `why` (design-skills 6.4).
pub struct Refused {
    pub inner: Arc<dyn Tool>,
    pub why: &'static str,
}

impl Tool for Refused {
    fn def(&self) -> ioti_router::ToolDef {
        self.inner.def()
    }

    fn call<'a>(
        &'a self,
        _args: Value,
        _cx: &'a ToolCx,
    ) -> futures::future::BoxFuture<'a, ToolOutput> {
        Box::pin(async move { ToolOutput::error(self.why) })
    }
}

/// memory_search, memory_get over the owner bot's memories, task_progress, report and task_report for its task (sub-agents).
pub fn sub_agent_tools(core: &Arc<Core>, bot_id: i64, task_id: i64) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(memory::Search {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(memory::Get {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(tasks::Progress {
            core: core.clone(),
            task_id,
        }),
        Arc::new(reports::TaskMidReport {
            core: core.clone(),
            task_id,
        }),
        Arc::new(reports::TaskReport {
            core: core.clone(),
            task_id,
        }),
    ]
}

/// Selectable tool names (`Bot.tools`), sorted: the coding tools and `image_generate`, all registered by
/// `register_base` (`selectable_names_are_registered` keeps them in step).
pub fn names() -> Vec<String> {
    let mut names: Vec<String> = [
        "read",
        "write",
        "edit",
        "bash",
        "grep",
        "glob",
        "web_search",
        "web_fetch",
        image::NAME,
    ]
    .map(String::from)
    .into();
    names.sort();
    names
}

/// Decodes tool arguments; the error tells the model what was expected.
fn parse<T: DeserializeOwned>(tool: &str, args: Value, schema: &Value) -> Result<T, ToolOutput> {
    serde_json::from_value(args).map_err(|e| {
        ToolOutput::error(format!("Invalid arguments for `{tool}`: {e}. Call it again with arguments matching this schema: {schema}"))
    })
}

/// Resolves `path` (relative to `cx.cwd`, or absolute) and rejects anything outside `cx.cwd` (except the
/// shared USER.md), symlinks included.
fn resolve(cx: &ToolCx, path: &str) -> Result<PathBuf, ToolOutput> {
    resolve_in(cx, path, false)
}

/// Like `resolve`, but also accepts this thread's spilled tool outputs (`cx.spill_dir`).
fn resolve_readable(cx: &ToolCx, path: &str) -> Result<PathBuf, ToolOutput> {
    resolve_in(cx, path, true)
}

fn resolve_in(cx: &ToolCx, path: &str, allow_spill: bool) -> Result<PathBuf, ToolOutput> {
    let root = cx.cwd.canonicalize().unwrap_or_else(|_| cx.cwd.clone());
    let p = Path::new(path);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let mut lexical = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            c => lexical.push(c),
        }
    }
    // Canonicalize the longest existing ancestor so symlinks cannot escape the root.
    let mut existing = lexical.clone();
    let mut rest = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(name) => rest.push(name.to_os_string()),
            None => break,
        }
        existing.pop();
    }
    let mut real = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        real.push(name);
    }
    if real.starts_with(&root) {
        return Ok(real);
    }
    if allow_spill && let Some(dir) = &cx.spill_dir {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if real.starts_with(&dir) {
            return Ok(real);
        }
    }
    // The shared USER.md (data dir) is editable too. ponytail: the data dir is derived from the spill dir
    // (`data_dir/tool-outputs/<thread>`, always set by `agent::run`) instead of a new ToolCx field.
    if let Some(data_dir) = cx.spill_dir.as_deref().and_then(|d| d.parent()?.parent()) {
        let data_dir = data_dir
            .canonicalize()
            .unwrap_or_else(|_| data_dir.to_path_buf());
        if real == crate::persona::user_path(&data_dir) {
            return Ok(real);
        }
    }
    Err(ToolOutput::error(format!(
        "`{path}` is outside the working directory {}. Use a path inside it (relative paths resolve against it).",
        root.display()
    )))
}

/// `path` relative to `cx.cwd` for display.
fn display(cx: &ToolCx, path: &Path) -> String {
    let root = cx.cwd.canonicalize().unwrap_or_else(|_| cx.cwd.clone());
    path.strip_prefix(&root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests;
