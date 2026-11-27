//! OWNER: CoreBots. Built-in tools (fs, shell, search, web, memory, tasks).

mod fs;
mod hashline;
pub mod image;
pub mod letters;
mod memory;
mod projects;
mod reports;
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

/// read, write, edit, bash, grep, glob (confined to `ToolCx::cwd`), web_search, web_fetch.
pub fn coding_tools(core: &Arc<Core>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(fs::Read),
        Arc::new(fs::Write),
        Arc::new(fs::Edit),
        Arc::new(shell::Bash),
        Arc::new(search::Grep::default()),
        Arc::new(search::Glob),
        Arc::new(web_search::WebSearch::new(core)),
        Arc::new(web_fetch::WebFetch::new(core, false)),
    ]
}

/// The coding tools and `image_generate` named in `Bot.tools`; empty = all of them.
pub fn configured(core: &Arc<Core>, bot_id: i64, names: &[String]) -> Vec<Arc<dyn Tool>> {
    let mut all = coding_tools(core);
    if let Some(b) = all.iter_mut().find(|t| t.def().name == "bash") {
        *b = Arc::new(shell::ConfiguredBash { core: core.clone() });
    }
    all.push(Arc::new(image::ImageGenerate {
        core: core.clone(),
        bot_id,
    }));
    if !names.is_empty() {
        all.retain(|t| names.contains(&t.def().name));
    }
    all
}

/// `web_search` and the `web_fetch` that reads public addresses only (`ioti_web::guard`), which a conversation with a
/// channel has whatever the bot's tools (design-multi-speaker 5.3, design-thread-unification 4.5).
pub fn channel_web_tools(core: &Arc<Core>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(web_search::WebSearch::new(core)),
        Arc::new(web_fetch::WebFetch::new(core, true)),
    ]
}

/// read, grep, glob, web_search, web_fetch (inspection-only agents).
pub fn read_only_tools(core: &Arc<Core>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(fs::Read),
        Arc::new(search::Grep::default()),
        Arc::new(search::Glob),
        Arc::new(web_search::WebSearch::new(core)),
        Arc::new(web_fetch::WebFetch::new(core, false)),
    ]
}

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

/// memory_search, memory_get, memory_add, memory_update, memory_remove over the bot's memories and the projects it leads.
pub fn memory_tools(core: &Arc<Core>, bot_id: i64) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(memory::Search {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(memory::Get {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(memory::Add {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(memory::Update {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(memory::Remove {
            core: core.clone(),
            bot_id,
        }),
    ]
}

/// `memory_tools` as a conversation with a channel lists them (design-multi-speaker 4.1): described without
/// USER.md, and memory_add takes a `scope` to write what the bot keeps about a speaker. Whether a call is in a
/// channel comes from its thread.
pub fn channel_memory_tools(core: &Arc<Core>, bot_id: i64) -> Vec<Arc<dyn Tool>> {
    let c = || core.clone();
    vec![
        Arc::new(memory::InChannel(memory::Search { core: c(), bot_id })),
        Arc::new(memory::InChannel(memory::Get { core: c(), bot_id })),
        Arc::new(memory::InChannel(memory::Add { core: c(), bot_id })),
        Arc::new(memory::InChannel(memory::Update { core: c(), bot_id })),
        Arc::new(memory::InChannel(memory::Remove { core: c(), bot_id })),
    ]
}

/// task_create, task_list, task_get, task_message, task_cancel over the bot's own tasks (orchestrator),
/// report (reports for the user: report cards with answer forms), ask_user (quick forms for what must be
/// asked right away) and the project tools.
pub fn task_tools(core: &Arc<Core>, bot_id: i64) -> Vec<Arc<dyn Tool>> {
    let mut all: Vec<Arc<dyn Tool>> = tasks::NAMES
        .into_iter()
        .map(|name| {
            Arc::new(tasks::Orchestrate {
                core: core.clone(),
                bot_id,
                name,
            }) as Arc<dyn Tool>
        })
        .collect();
    all.push(Arc::new(reports::BotReport {
        core: core.clone(),
        bot_id,
    }));
    all.push(Arc::new(reports::AskUser {
        core: core.clone(),
        bot_id,
    }));
    all.extend(project_tools(core, bot_id));
    all
}

/// bot_list and bot_message: letters to the user's other bots (a bot's own thread only).
pub fn letter_tools(core: &Arc<Core>, bot_id: i64) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(letters::BotList {
            core: core.clone(),
            bot_id,
        }),
        Arc::new(letters::BotMessage {
            core: core.clone(),
            bot_id,
        }),
    ]
}

/// project_list, project_create, project_update (orchestrator; sub-agents get none).
pub fn project_tools(core: &Arc<Core>, bot_id: i64) -> Vec<Arc<dyn Tool>> {
    projects::NAMES
        .into_iter()
        .map(|name| {
            Arc::new(projects::Projects {
                core: core.clone(),
                bot_id,
                name,
            }) as Arc<dyn Tool>
        })
        .collect()
}

/// routine_list, routine_create, routine_update, routine_delete, routine_run over the bot's own routines.
pub fn routine_tools(core: &Arc<Core>, bot_id: i64) -> Vec<Arc<dyn Tool>> {
    routines::NAMES
        .into_iter()
        .map(|name| {
            Arc::new(routines::Routines {
                core: core.clone(),
                bot_id,
                name,
            }) as Arc<dyn Tool>
        })
        .collect()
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

/// Selectable tool names (`Bot.tools`), sorted: the coding tools and `image_generate`.
/// Listed by hand since building the tools takes a `Core`; `configured_filters_coding_tools` keeps them in step.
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
