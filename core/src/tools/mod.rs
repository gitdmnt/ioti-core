//! OWNER: Core. Built-in tools (fs, shell, search, web, memory, skills, routines, images) and their registry.

pub mod conversation;
mod fs;
mod hashline;
pub mod image;
pub mod lists;
pub mod memory;
mod registry;
mod routines;
mod search;
pub mod shell;
mod skills;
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
/// (described without USER.md in a channel, design-multi-speaker 4.1), skill (read only in a channel), the routine
/// tools over the bot's own routines, and the MCP servers assigned to the bot.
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
            let thread_id = turn.thread_id;
            Some(Arc::new(image::ImageGenerate {
                core: core.clone(),
                scope: crate::memory::own_scope(core, turn).ok().flatten(),
                roles: Box::new(move |core| Ok(core.turn_setup(thread_id)?.roles)),
            }))
        }),
    );
    reg.register(
        "memory_search",
        make(|core, turn| memory_tool(turn, memory::Search { core: core.clone() })),
    );
    reg.register(
        "conversation_search",
        make(|core, _| Some(Arc::new(conversation::Search { core: core.clone() }))),
    );
    reg.register(
        "memory_get",
        make(|core, turn| memory_tool(turn, memory::Get { core: core.clone() })),
    );
    reg.register(
        "memory_add",
        make(|core, turn| memory_tool(turn, memory::Add::new(core, turn))),
    );
    reg.register(
        "memory_update",
        make(|core, turn| memory_tool(turn, memory::Update { core: core.clone() })),
    );
    reg.register(
        "memory_remove",
        make(|core, turn| memory_tool(turn, memory::Remove { core: core.clone() })),
    );
    reg.register(
        "skill",
        make(|core, turn| {
            let view = crate::skills::View::of_turn(core, turn)
                .inspect_err(|e| tracing::warn!("skill: the turn's skills: {e:#}"))
                .ok()?;
            Some(Arc::new(skills::Read {
                core: core.clone(),
                view,
                rename: turn.channel.is_none(),
            }))
        }),
    );
    for name in routines::NAMES {
        reg.register(
            name,
            make(move |core, turn| {
                Some(Arc::new(routines::Routines {
                    core: core.clone(),
                    thread_id: turn.thread_id,
                    name,
                }))
            }),
        );
    }
    reg.register_source(Arc::new(crate::mcp_config::Servers));
}

/// `f` as a `MakeTool` (a closure passed here gets the signature the trait wants).
pub fn make(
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

/// `skill`: reads (and renames) the skills the bot sees, plus the ones of `project` for a task in one.
pub fn skill_tool(core: &Arc<Core>, bot_id: i64, project: Option<i64>) -> Arc<dyn Tool> {
    skill_view_tool(
        core,
        crate::skills::View {
            bot: Some(bot_id),
            project,
        },
    )
}

/// `skill` over the skills of `view`, with `rename`.
pub fn skill_view_tool(core: &Arc<Core>, view: crate::skills::View) -> Arc<dyn Tool> {
    Arc::new(skills::Read {
        core: core.clone(),
        view,
        rename: true,
    })
}

/// What the review after a task of `bot` in `project` may run from core (design-skills 6.4): `skill`,
/// `memory_search` and `memory_get`, with the definitions the task's own list has. It writes skills with the file
/// tools the host gives it.
pub fn review_tools(core: &Arc<Core>, bot: i64, project: Option<i64>) -> Vec<Arc<dyn Tool>> {
    vec![
        skill_tool(core, bot, project),
        Arc::new(memory::Search { core: core.clone() }),
        Arc::new(memory::Get { core: core.clone() }),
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
pub fn parse<T: DeserializeOwned>(
    tool: &str,
    args: Value,
    schema: &Value,
) -> Result<T, ToolOutput> {
    serde_json::from_value(args).map_err(|e| {
        ToolOutput::error(format!("Invalid arguments for `{tool}`: {e}. Call it again with arguments matching this schema: {schema}"))
    })
}

/// Resolves `path` (relative to `cx.cwd`, or absolute) for `write` and `edit` and rejects anything outside
/// `cx.cwd` (except the shared USER.md, `data_dir/SOUL.md`, the skill directories of `skill_dirs` and
/// `data_dir/mcp`), symlinks included.
fn resolve(cx: &ToolCx, path: &str) -> Result<PathBuf, ToolOutput> {
    let (root, real) = absolute(cx, path, false);
    if real.starts_with(&root) {
        return Ok(real);
    }
    // The shared USER.md, the SOUL.md some hosts keep in the data dir (their bots work in a subdirectory of
    // it), the skill directories and the MCP scripts (data dir) are editable too. ponytail:
    // the data dir is derived from the spill dir (`data_dir/tool-outputs/<thread>`, always set by
    // `agent::run`) instead of a new ToolCx field.
    if let Some(data_dir) = cx.spill_dir.as_deref().and_then(|d| d.parent()?.parent()) {
        let data_dir =
            ioti_platform::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        if real == crate::persona::user_path(&data_dir)
            || real == data_dir.join(crate::persona::SOUL_FILE)
        {
            return Ok(real);
        }
        let mcp = data_dir.join("mcp");
        if skill_dirs(&data_dir, ioti_platform::dirs::home().as_deref())
            .iter()
            .chain([&mcp])
            .any(|d| {
                real.starts_with(ioti_platform::fs::canonicalize(d).unwrap_or_else(|_| d.clone()))
            })
        {
            return Ok(real);
        }
    }
    Err(ToolOutput::error(format!(
        "`{path}` is outside the working directory {}, where `write` and `edit` cannot write. Use a path inside it (relative paths resolve against it).",
        root.display()
    )))
}

/// Resolves `path` (relative to `cx.cwd`, `~/` for the home directory, or absolute) for the tools that only
/// read (`read`, `grep`, `glob`): anywhere, since `bash` reads the same files without limit. Whether `edit`
/// may write the file is `resolve`'s answer.
fn resolve_readable(cx: &ToolCx, path: &str) -> PathBuf {
    absolute(cx, path, true).1
}

/// The canonical `cx.cwd` and `path` made absolute against it (`~/` against the home directory when
/// `tilde`), `..` removed and the longest existing ancestor canonicalized so symlinks cannot escape the root.
fn absolute(cx: &ToolCx, path: &str, tilde: bool) -> (PathBuf, PathBuf) {
    let root = ioti_platform::fs::canonicalize(&cx.cwd).unwrap_or_else(|_| cx.cwd.clone());
    let home = ioti_platform::dirs::home().filter(|_| tilde);
    let joined = match (path.strip_prefix('~'), &home) {
        (Some(""), Some(h)) => h.clone(),
        (Some(rest), Some(h)) if rest.starts_with(['/', '\\']) => h.join(&rest[1..]),
        _ if Path::new(path).is_absolute() => PathBuf::from(path),
        _ => root.join(path),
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
    let mut existing = lexical.clone();
    let mut rest = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(name) => rest.push(name.to_os_string()),
            None => break,
        }
        existing.pop();
    }
    let mut real = ioti_platform::fs::canonicalize(&existing).unwrap_or(existing);
    for name in rest.into_iter().rev() {
        real.push(name);
    }
    (root, real)
}

/// Skill directories outside the working directory that `write` and `edit` may write: the skills
/// shared by every bot and `~/.claude/skills`.
fn skill_dirs(data_dir: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![crate::skills::shared_dir(data_dir)];
    dirs.extend(home.map(|h| h.join(".claude/skills")));
    dirs
}

/// `path` relative to `cx.cwd` for display, with `/` between its names on every system: what models write, and
/// what the tools take back.
fn display(cx: &ToolCx, path: &Path) -> String {
    let root = ioti_platform::fs::canonicalize(&cx.cwd).unwrap_or_else(|_| cx.cwd.clone());
    match path.strip_prefix(&root) {
        Ok(rel) => slashed(rel),
        Err(_) => path.display().to_string(),
    }
}

/// The relative path `rel` with `/` between its names.
pub(crate) fn slashed(rel: &Path) -> String {
    let names: Vec<_> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    names.join("/")
}

#[cfg(test)]
mod tests;
