//! Orchestrator task tools (task_create, task_list, task_get, task_message, task_cancel, task_move,
//! task_merge) and the sub-agent's task_progress.
//!
//! Projects are not in the bot's prompt: `project` takes an id or a name the bot looked up with
//! `project_list`, or the path of a repository, which is registered on the spot.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::projects::{self, Project};
use crate::scope::Scope;
use crate::tasks::{self, Task, TaskInput};
use crate::{Core, bots, roles, worktree};

pub const NAMES: [&str; 7] = [
    "task_cancel",
    "task_create",
    "task_get",
    "task_list",
    "task_merge",
    "task_message",
    "task_move",
];
pub const PROGRESS: &str = "task_progress";

/// One of the orchestrator tools (`name` in `NAMES`), scoped to the bot's own tasks.
pub struct Orchestrate {
    pub core: Arc<Core>,
    pub bot_id: i64,
    pub name: &'static str,
}

#[derive(Deserialize)]
struct IdArgs {
    id: i64,
}

#[derive(Deserialize)]
struct CreateArgs {
    title: String,
    goal: String,
    scope: Scope,
    acceptance: String,
    solution_space: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    role: Option<String>,
    /// Id, name or path; `project_id` is the old name of the argument.
    #[serde(default, alias = "project_id")]
    project: Option<Value>,
    #[serde(default)]
    worktree: Option<bool>,
    #[serde(default)]
    skills: Vec<String>,
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    include_finished: bool,
}

#[derive(Deserialize)]
struct MessageArgs {
    id: i64,
    text: String,
}

#[derive(Deserialize)]
struct MoveArgs {
    id: i64,
    /// Required; null = the bot's workspace.
    project: Value,
    #[serde(default)]
    worktree: Option<bool>,
}

#[derive(Deserialize)]
struct MergeArgs {
    id: i64,
    #[serde(default)]
    integrate: Option<String>,
}

fn id_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "id": { "type": "integer", "description": "Task id." } },
        "required": ["id"]
    })
}

const PROJECT: &str = "Project id or name (look them up with `project_list`: projects are not in your prompt), \
    or the absolute path of a repository, which is registered on the spot as with project_create.";

impl Orchestrate {
    fn schema(&self) -> Value {
        match self.name {
            "task_create" => json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short title shown to the user." },
                    "goal": { "type": "string", "description": "What the work is for and what it is, self-contained: the sub-agent starts blank, so give the context it needs." },
                    "scope": {
                        "type": "object",
                        "description": "What the task may change and what must stay as it is. For a task in a project the harness checks the task's branch against `paths` and `may_delete` before it merges: a file added or changed outside `paths`, or a file deleted outside `may_delete`, holds the merge and the user decides on a report card when the user turned the scope check on in the settings (`scope_check`); with it off (the default) the branch is merged and the merge line of the handover lists those files.",
                        "properties": {
                            "paths": { "type": "array", "items": { "type": "string" }, "description": "Globs of the files the task may add or change, relative to the repository root: `*` and `?` stay inside one directory, `**` crosses directories, a trailing `/` means everything under that directory. E.g. `[\"crates/core/src/tasks.rs\", \"crates/core/src/tools/**\", \"src/views/*.tsx\", \"docs/\"]`. Name the tests and docs the work touches too. Required for a task in a project (not with `worktree: false`); without a project it is not checked." },
                            "may_delete": { "type": "array", "items": { "type": "string" }, "description": "Globs (same syntax) of the files the task may delete or rename away. Default: none, so every deletion is outside the scope, also inside `paths` (it holds the merge when the scope check is on)." },
                            "invariants": { "type": "string", "description": "What must not change: behaviour, looks, interfaces, areas other work is touching, features not to add." }
                        },
                        "required": ["invariants"]
                    },
                    "acceptance": { "type": "string", "description": "The observable results that make the work done: behaviour, tests, checks to run." },
                    "solution_space": { "type": "string", "description": "How open the problem is: the fix or design is given, or which causes or designs are left to the sub-agent. E.g. `one fix: rename, names given`; `several retry API shapes; error classes to choose`; `deadlock cause open, no repro`." },
                    "role": { "type": "string", "description": "Model role (see the tool description); sets model and reasoning effort. Default: `default`." },
                    "model": { "type": "string", "description": "`provider/id`; overrides the role's model. Rarely needed." },
                    "project": { "type": ["integer", "string"], "description": format!("Work in this project's repository. {PROJECT} The task gets its own git worktree and branch, and the harness merges its commits into the default branch when a turn ends. Do not write the repository's path into the other fields. Default: your workspace.") },
                    "worktree": { "type": "boolean", "description": "With `project`: false runs the task in the project's main checkout, without a worktree or branch, for reading and research only (it must not change files there). Default true." },
                    "skills": { "type": "array", "items": { "type": "string" }, "description": "Names of skills (your Skills list, or the project's) the sub-agent must read before it starts; it is told so in front of the instruction. Do not copy a skill's text into the other fields." }
                },
                "required": ["title", "goal", "scope", "acceptance", "solution_space"]
            }),
            "task_list" => json!({
                "type": "object",
                "properties": {
                    "include_finished": { "type": "boolean", "description": "Also list done/failed/cancelled tasks. Default false." }
                }
            }),
            "task_message" => json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Task id." },
                    "text": { "type": "string", "description": "Instruction for the sub-agent." }
                },
                "required": ["id", "text"]
            }),
            "task_move" => json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Task id." },
                    "project": { "type": ["integer", "string", "null"], "description": format!("Where the task works from now on. {PROJECT} null: your workspace (no project).") },
                    "worktree": { "type": "boolean", "description": "With a project: false works in its main checkout (read only). Default: as before." }
                },
                "required": ["id", "project"]
            }),
            "task_merge" => json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Task id." },
                    "integrate": { "type": "string", "enum": projects::INTEGRATE, "description": "First change how this task integrates: `local` (rebase and fast-forward) or `pr` (pull request). Default: as before." }
                },
                "required": ["id"]
            }),
            _ => id_schema(),
        }
    }

    fn description(&self) -> &'static str {
        match self.name {
            "task_create" => {
                "Start a sub-agent task that does the work (code, files, shell, research). Returns its id; \
                 when a turn finishes, its structured report arrives as <system-input>, or, when it carries \
                 decisions for the user, is shown to the user as a report card (`report`). For work in a repository pass \
                 `project` (find its id or name with `project_list`). The instruction has four parts, all \
                 required and none empty: `goal`, `scope` (the files it may change, as globs the harness \
                 enforces at the merge, and the invariants), `acceptance` and `solution_space`. The sub-agent \
                 gets them under one heading each."
            }
            "task_list" => {
                "List your tasks: `#id [status] title`, project and merge state, progress note and percent."
            }
            "task_get" => {
                "A task's details as JSON: status, note, percent, instruction and result (once finished). For \
                 a task in a project also `project`, `worktree`, `worktree_state` (ready; none: cleaned up or \
                 not made yet; missing: recorded but not on disk; the next turn makes it again in both), \
                 `branch`, `merge_state` (none, pending, merged, held, conflict, hook_failed, blocked, pr_open, \
                 stacked, pr_closed), `pr_url`, and `diff`: commits ahead of and behind the default branch, \
                 `git diff --stat` of the branch, uncommitted files in the worktree."
            }
            "task_message" => {
                "Send a follow-up instruction to a task. Interrupts its running turn; reopens a finished task."
            }
            "task_move" => {
                "Move a task to another project, or with `project: null` to your workspace, when it was created \
                 in the wrong place or turns out to belong to another repository. Refused while its worktree has \
                 uncommitted changes or its branch has commits not merged yet (commits never move between \
                 repositories: merge them with task_merge or have the task drop them). A running turn is \
                 interrupted and goes on in the new place; a finished task works there when it reopens."
            }
            "task_merge" => {
                "Merge a finished task's branch into its project's default branch again: after the sub-agent \
                 held it (`hold_merge`), it ended in conflict or with a failed pre_merge hook, the main checkout \
                 blocked it, or a turn failed with commits. A conflict is not resolved here: send the task a \
                 task_message to resolve it, and the end of its turn merges again. With the scope check on in the \
                 settings, a branch that changes files outside the task's `scope` is not merged here either: the \
                 user decides on the task's report card."
            }
            _ => "Cancel a queued or running task.",
        }
    }

    fn own(&self, id: i64) -> Result<Task, ToolOutput> {
        match tasks::get(&self.core, id) {
            Ok(t) if t.bot_id == self.bot_id => Ok(t),
            _ => Err(ToolOutput::error(format!(
                "Task #{id} is not one of your tasks. Call task_list for valid ids."
            ))),
        }
    }

    async fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{} failed: {e:#}", self.name));
        let schema = self.schema();
        match self.name {
            "task_create" => {
                let a: CreateArgs = parse(self.name, args, &schema)?;
                let project = match &a.project {
                    Some(v) => Some(self.project(v).await?),
                    None => None,
                };
                let input = TaskInput {
                    title: a.title,
                    goal: a.goal,
                    scope: a.scope,
                    acceptance: a.acceptance,
                    solution_space: a.solution_space,
                    model: a.model,
                    role: a.role,
                    project_id: project.as_ref().map(|(p, _)| p.id),
                    worktree: a.worktree,
                    skills: a.skills,
                };
                let t = tasks::create(&self.core, self.bot_id, &input).map_err(fail)?;
                let mut s = String::new();
                if let Some((p, true)) = &project {
                    s.push_str(&registered(p));
                }
                s.push_str(&format!(
                    "Created task #{} \"{}\" ({}, role {}, model {}, effort {}){}. Its report arrives as <system-input>.",
                    t.id,
                    t.title,
                    t.status,
                    t.role.as_deref().unwrap_or("-"),
                    t.model,
                    t.effort.as_deref().unwrap_or("default"),
                    project.map(|(p, _)| place(&p, &t)).unwrap_or_default()
                ));
                Ok(s)
            }
            "task_list" => {
                let a: ListArgs = parse(self.name, args, &schema)?;
                let all =
                    tasks::list(&self.core, Some(self.bot_id), a.include_finished).map_err(fail)?;
                if all.is_empty() {
                    return Ok("No tasks.".into());
                }
                let projects = projects::list(&self.core).map_err(fail)?;
                Ok(all
                    .iter()
                    .map(|t| line(t, &projects))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "task_get" => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                let t = self.own(a.id)?;
                let v = details(&self.core, &t).map_err(fail)?;
                serde_json::to_string_pretty(&v).map_err(|e| fail(e.into()))
            }
            "task_message" => {
                let a: MessageArgs = parse(self.name, args, &schema)?;
                self.own(a.id)?;
                tasks::send_as(&self.core, a.id, a.text, false).map_err(fail)?;
                Ok(format!("Sent to task #{}; it runs next.", a.id))
            }
            "task_move" => {
                let a: MoveArgs = parse(self.name, args, &schema)?;
                self.own(a.id)?;
                let project = match &a.project {
                    Value::Null => None,
                    v => Some(self.project(v).await?),
                };
                let to = tasks::Move {
                    project_id: project.as_ref().map(|(p, _)| p.id),
                    worktree: a.worktree,
                };
                let (cwd, interrupted) = tasks::move_to(&self.core, a.id, to).map_err(fail)?;
                let mut s = String::new();
                if let Some((p, true)) = &project {
                    s.push_str(&registered(p));
                }
                let t = tasks::get(&self.core, a.id).map_err(fail)?;
                let target = match &project {
                    Some((p, _)) => format!("project {}", p.name),
                    None => "your workspace".into(),
                };
                s.push_str(&format!(
                    "Task #{} moved to {target}; it works in {} from {}.",
                    t.id,
                    cwd.display(),
                    if interrupted {
                        "now: its turn was interrupted and goes on there"
                    } else {
                        "its next turn (task_message reopens it)"
                    }
                ));
                Ok(s)
            }
            "task_merge" => {
                let a: MergeArgs = parse(self.name, args, &schema)?;
                self.own(a.id)?;
                tasks::merge(&self.core, a.id, a.integrate.as_deref())
                    .await
                    .map_err(fail)
            }
            _ => {
                let a: IdArgs = parse(self.name, args, &schema)?;
                self.own(a.id)?;
                tasks::cancel(&self.core, a.id).map_err(fail)?;
                Ok(format!("Task #{} cancelled.", a.id))
            }
        }
    }

    /// The `project` argument: an id (number or digits), a path (`/...` or `~/...`, registered when new) or
    /// a name. Returns the project and whether this call registered it.
    async fn project(&self, v: &Value) -> Result<(Project, bool), ToolOutput> {
        let err = |e: String| ToolOutput::error(format!("{} failed: {e}", self.name));
        let text = match v {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.trim().to_owned(),
            other => {
                return Err(err(format!(
                    "`project` must be an id, a name or a path, not {other}"
                )));
            }
        };
        let (p, new) = if let Ok(id) = text.parse::<i64>() {
            let p = projects::get(&self.core, id).map_err(|_| {
                err(format!(
                    "project #{id} does not exist. Call project_list for the registered ones."
                ))
            })?;
            (p, false)
        } else if text.starts_with('/') || text.starts_with('~') {
            let made = projects::register(&self.core, &text, None, self.bot_id)
                .await
                .map_err(|e| err(format!("{e:#}")))?;
            (made.project, !made.existed)
        } else {
            let all = projects::list(&self.core).map_err(|e| err(format!("{e:#}")))?;
            let found = all
                .iter()
                .find(|p| p.name == text)
                .or_else(|| all.iter().find(|p| p.name.eq_ignore_ascii_case(&text)));
            match found {
                Some(p) => (p.clone(), false),
                None => {
                    return Err(err(format!(
                        "no project is named {text:?}. Call project_list for the registered ones, or pass \
                         the repository's absolute path to register it."
                    )));
                }
            }
        };
        if p.archived_at.is_some() {
            return Err(err(format!(
                "project {} is archived. project_update with archived false brings it back.",
                p.name
            )));
        }
        Ok((p, new))
    }
}

fn registered(p: &Project) -> String {
    format!(
        "Registered project #{} {} at {} (branch {}); the user was notified. ",
        p.id, p.name, p.path, p.default_branch
    )
}

/// ` in project X (its own worktree)` for the created task.
fn place(p: &Project, t: &Task) -> String {
    if t.isolation == "none" {
        format!(" in the main checkout of project {} (read only)", p.name)
    } else {
        format!(
            " in project {}, on its own worktree and branch `{}`",
            p.name,
            worktree::branch_name(t.id)
        )
    }
}

fn line(t: &Task, projects: &[Project]) -> String {
    let mut s = format!("#{} [{}] {}", t.id, t.status, t.title);
    if let Some(pid) = t.project_id {
        let name = projects
            .iter()
            .find(|p| p.id == pid)
            .map_or_else(|| format!("#{pid}"), |p| p.name.clone());
        s.push_str(&format!(" (project {name}"));
        if t.isolation == "none" {
            s.push_str(", main checkout");
        } else if t.merge_state != "none" {
            s.push_str(&format!(", merge {}", t.merge_state));
        }
        s.push(')');
    }
    if let Some(a) = &t.activity {
        s.push_str(&format!(" (running {a})"));
    }
    if !t.note.is_empty() {
        s.push_str(&format!(" — {}", t.note));
    }
    if let Some(p) = t.percent {
        s.push_str(&format!(" ({p}%)"));
    }
    s
}

/// `task_get`: the task, plus its project and how its branch stands (design 5.9).
fn details(core: &Core, t: &Task) -> anyhow::Result<Value> {
    let mut v = serde_json::to_value(t)?;
    if let Some(pid) = t.project_id {
        let p = projects::get(core, pid)?;
        v["project"] = json!({
            "id": p.id,
            "name": p.name,
            "path": p.path,
            "default_branch": p.default_branch,
            "integrate": t.integrate.as_deref().unwrap_or(&p.integrate),
        });
        if t.isolation == "worktree" {
            v["worktree_state"] = json!(match t.worktree.as_deref() {
                Some(tree) if worktree::is_tree(std::path::Path::new(tree)) => "ready",
                Some(_) => "missing",
                None => "none",
            });
        }
        v["diff"] = match worktree::diff(core, t.id) {
            Ok(d) => serde_json::to_value(d)?,
            Err(e) => json!({ "error": format!("{e:#}") }),
        };
    }
    Ok(v)
}

impl Tool for Orchestrate {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name.into(),
            description: match self.name {
                // The bot's roles change only when the bot is edited, so the tool block stays cacheable.
                "task_create" => format!(
                    "{} Roles (name (model, effort)): {}. Pick `smol` for simple or mechanical work, \
                     `slow` for hard reasoning or design; otherwise omit.",
                    self.description(),
                    bots::get(&self.core, self.bot_id)
                        .map(|b| roles::describe(&b.model_roles, &b.model, b.effort))
                        .unwrap_or_else(|e| format!("unavailable ({e:#})"))
                ),
                _ => self.description().into(),
            },
            parameters: self.schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { self.run(args).await.map_or_else(|e| e, ToolOutput::text) })
    }
}

pub struct Progress {
    pub core: Arc<Core>,
    pub task_id: i64,
}

#[derive(Deserialize)]
struct ProgressArgs {
    note: String,
    percent: Option<i64>,
}

fn progress_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "note": { "type": "string", "description": "One short line: what is done, what is next." },
            "percent": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Estimated completion, when you can tell." }
        },
        "required": ["note"]
    })
}

impl Tool for Progress {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: PROGRESS.into(),
            description:
                "Report progress on your task to the user and the orchestrator (shown live).".into(),
            parameters: progress_schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ProgressArgs = match parse(PROGRESS, args, &progress_schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            match tasks::progress(&self.core, self.task_id, &a.note, a.percent) {
                Ok(()) => ToolOutput::text("Progress recorded."),
                Err(e) => ToolOutput::error(format!("task_progress failed: {e:#}")),
            }
        })
    }
}
