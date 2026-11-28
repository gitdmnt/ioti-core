//! Orchestrator project tools (project_list, project_create, project_update), design 4.
//!
//! The project list and project memory are not in the bot's prompt: a bot sees them when it asks for them
//! here (`project_list`) or when it registers a project (`project_create`).

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::memory;
use crate::projects::{self, Patch, Project, ProjectRow};
use crate::{Core, bots};

pub const NAMES: [&str; 3] = ["project_create", "project_list", "project_update"];

/// One of the project tools (`name` in `NAMES`) for the bot's main thread.
pub struct Projects {
    pub core: Arc<Core>,
    pub bot_id: i64,
    pub name: &'static str,
}

#[derive(Deserialize)]
struct ListArgs {
    id: Option<i64>,
}

#[derive(Deserialize)]
struct CreateArgs {
    path: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct UpdateArgs {
    id: i64,
    #[serde(flatten)]
    patch: Patch,
}

impl Projects {
    fn schema(&self) -> Value {
        match self.name {
            "project_list" => json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "One project's details and memory (archived ones too). Omit to list the projects." }
                }
            }),
            "project_create" => json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path (or ~/...) of the repository or of the directory to make one of." },
                    "name": { "type": "string", "description": "Project name. Default: the directory name." }
                },
                "required": ["path"]
            }),
            _ => json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer", "description": "Project id." },
                    "name": { "type": "string" },
                    "default_branch": { "type": "string", "description": "An existing local branch." },
                    "integrate": { "type": "string", "enum": projects::INTEGRATE, "description": "How finished tasks are integrated: `local` (rebase and fast-forward) or `pr` (needs a GitHub remote and `gh auth`)." },
                    "carry": { "type": "array", "items": { "type": "string" }, "description": "Relative paths cloned into each new task worktree (e.g. `target`, `node_modules`). Empty = detected." },
                    "archived": { "type": "boolean", "description": "true hides the project from project_list; false brings it back." }
                },
                "required": ["id"]
            }),
        }
    }

    fn description(&self) -> &'static str {
        match self.name {
            "project_list" => {
                "List the registered projects (repositories tasks work in): `#id name path (branch, integrate) \
                 running n, waiting n, worktrees n`. They are not in your prompt, so call this to find one. With \
                 `id`: that project's details and its memory."
            }
            "project_create" => {
                "Register a repository as a project. A subdirectory registers its repository root; a path already \
                 registered returns that project (safe to repeat). A directory that is no git repository gets \
                 `git init` and a first commit of its contents, unless the place is refused (outside the home, \
                 hidden or system folders, a storage folder like ~/Documents itself, a folder holding \
                 repositories, or over 5,000 files, 200 MB or a 50 MB file); a missing directory whose parent \
                 exists is made. The user is notified. Returns the project and, for one that existed, its memory."
            }
            _ => {
                "Change a project's name, default branch, integration (`local` or `pr`), carried paths or \
                 archived state. Only the given fields change; the path cannot."
            }
        }
    }

    async fn run(&self, args: Value) -> Result<String, ToolOutput> {
        let fail = |e: anyhow::Error| ToolOutput::error(format!("{} failed: {e:#}", self.name));
        let schema = self.schema();
        match self.name {
            "project_list" => {
                let a: ListArgs = parse(self.name, args, &schema)?;
                let rows = projects::rows(&self.core).map_err(fail)?;
                match a.id {
                    Some(id) => match rows.iter().find(|r| r.project.id == id) {
                        Some(r) => details(&self.core, self.bot_id, r).map_err(fail),
                        None => Err(ToolOutput::error(format!(
                            "Project #{id} does not exist. Call project_list without arguments for the ids."
                        ))),
                    },
                    None => {
                        let lines: Vec<String> = rows
                            .iter()
                            .filter(|r| r.project.archived_at.is_none())
                            .map(line)
                            .collect();
                        if lines.is_empty() {
                            return Ok(
                                "No projects. Register a repository with project_create.".into()
                            );
                        }
                        Ok(format!(
                            "{}\n\nCall project_list with an id for a project's details and memory.",
                            lines.join("\n")
                        ))
                    }
                }
            }
            "project_create" => {
                let a: CreateArgs = parse(self.name, args, &schema)?;
                let made = projects::register(&self.core, &a.path, a.name.as_deref(), self.bot_id)
                    .await
                    .map_err(fail)?;
                let p = &made.project;
                if made.existed {
                    let row = projects::rows(&self.core)
                        .map_err(fail)?
                        .into_iter()
                        .find(|r| r.project.id == p.id)
                        .ok_or_else(|| fail(anyhow::anyhow!("project #{} vanished", p.id)))?;
                    return Ok(format!(
                        "Already registered; nothing changed.\n{}",
                        details(&self.core, self.bot_id, &row).map_err(fail)?
                    ));
                }
                let init = if made.initialized {
                    " It was no git repository: git init ran and committed its contents as `Initial commit` on main."
                } else {
                    ""
                };
                Ok(format!(
                    "Registered project #{} {} at {} (branch {}, {}).{init} The user was notified. Pass project {} \
                     to task_create to work in it.",
                    p.id, p.name, p.path, p.default_branch, p.integrate, p.id
                ))
            }
            _ => {
                let a: UpdateArgs = parse(self.name, args, &schema)?;
                let p = projects::update(&self.core, a.id, &a.patch).map_err(fail)?;
                Ok(format!("Updated: {}", summary(&p)))
            }
        }
    }
}

/// `#id name path (branch b, integrate)`, plus `archived`.
fn summary(p: &Project) -> String {
    let archived = if p.archived_at.is_some() {
        ", archived"
    } else {
        ""
    };
    format!(
        "#{} {} {} (branch {}, {}{archived})",
        p.id, p.name, p.path, p.default_branch, p.integrate
    )
}

fn line(r: &ProjectRow) -> String {
    format!(
        "{} running {}, waiting {}, worktrees {}",
        summary(&r.project),
        r.running_tasks,
        r.waiting_tasks,
        r.worktrees
    )
}

/// One project in full, with its memory (pinned bodies and the index, within the memory budgets).
fn details(core: &Core, bot_id: i64, r: &ProjectRow) -> anyhow::Result<String> {
    let p = &r.project;
    let remote = match (&p.remote, &p.github_repo) {
        (Some(remote), Some(gh)) => format!("{remote} (GitHub {gh})"),
        (Some(remote), None) => remote.clone(),
        _ => "none".into(),
    };
    let carry = if p.carry.is_empty() {
        "detected".into()
    } else {
        p.carry.join(", ")
    };
    let lead = match p.bot_id {
        Some(id) if id == bot_id => "you".into(),
        Some(id) => bots::get(core, id).map_or_else(|_| format!("bot {id}"), |b| b.name),
        None => "none".into(),
    };
    let mem = memory::render_for_prompt(core, crate::projects::scope(p.id))?;
    let mem = if mem.trim().is_empty() {
        "none".to_string()
    } else if p.bot_id == Some(bot_id) {
        mem
    } else {
        format!(
            "{mem}\n(memory_search and memory_get reach this memory only in projects you lead.)"
        )
    };
    Ok(format!(
        "{}\nremote: {remote}\nbranches left behind: {}\ncarried into worktrees: {carry}\nmemory held by: {lead}\n\
         Pass project {} to task_create to work in it.\n\n# Project memory\n\n{mem}",
        line(r),
        r.branches,
        p.id
    ))
}

impl Tool for Projects {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name.into(),
            description: self.description().into(),
            parameters: self.schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { self.run(args).await.map_or_else(|e| e, ToolOutput::text) })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::projects::tests::core_with;
    use crate::worktree::tests::sh;
    use crate::{CoreEvent, NotificationKind};

    async fn call(tools: &[Arc<dyn Tool>], name: &str, args: Value) -> (String, bool) {
        let cx = ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
        };
        let tool = tools.iter().find(|t| t.def().name == name).unwrap();
        let out = tool.call(args, &cx).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                ioti_router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        (text, out.is_error)
    }

    fn repo(home: &Path, name: &str) -> std::path::PathBuf {
        let dir = home.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        sh(
            &dir,
            "git init -q -b main && git config user.name t && git config user.email t@t && echo hi > README.md && git add -A && git commit -qm init",
        );
        dir
    }

    #[tokio::test]
    async fn list_create_update_and_the_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let core = core_with(Arc::new(ioti_router::ScriptedLlm::default()), tmp.path());
        let home = tmp.path().join("home");
        std::fs::create_dir(&home).unwrap();
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'test/m', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0);
                     UPDATE bots SET thread_id = 1;",
                )?;
                Ok(())
            })
            .unwrap();
        let tools = crate::agent::testutil::tools(&core, 1);
        let mut events = core.events.subscribe();

        let (out, err) = call(&tools, "project_list", json!({})).await;
        assert!(!err && out.contains("No projects"), "{out}");

        let dir = repo(&home, "alpha");
        let (out, err) = call(
            &tools,
            "project_create",
            json!({"path": dir.join("sub").to_string_lossy()}),
        )
        .await;
        // `sub` does not exist and its parent is a repository.
        assert!(err && out.contains("inside the repository"), "{out}");
        let (out, err) = call(
            &tools,
            "project_create",
            json!({"path": dir.to_string_lossy()}),
        )
        .await;
        assert!(
            !err && out.starts_with("Registered project #1 alpha"),
            "{out}"
        );
        let n = loop {
            if let CoreEvent::Notification(n) = events.recv().await.unwrap() {
                break n;
            }
        };
        assert_eq!(n.kind, NotificationKind::ProjectRegistered);
        assert!(
            n.title.contains("alpha") && n.body.contains("alpha"),
            "{n:?}"
        );
        assert_eq!(projects::get(&core, 1).unwrap().bot_id, Some(1));

        // A plain directory is initialized; the notice says so.
        let plain = home.join("notes");
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("a.md"), "x").unwrap();
        let (out, err) = call(
            &tools,
            "project_create",
            json!({"path": "~/notes", "name": "n"}),
        )
        .await;
        assert!(!err && out.contains("git init ran"), "{out}");
        let n = loop {
            if let CoreEvent::Notification(n) = events.recv().await.unwrap() {
                break n;
            }
        };
        assert!(n.body.contains("git init"), "{n:?}");

        // Again: the project as it is, with its memory; no second notice.
        memory::add(
            &core,
            crate::projects::scope(1),
            &memory::NewMemory::new("pinned", "run bun test", "user"),
        )
        .unwrap();
        let (out, err) = call(
            &tools,
            "project_create",
            json!({"path": dir.to_string_lossy()}),
        )
        .await;
        assert!(
            !err && out.starts_with("Already registered") && out.contains("run bun test"),
            "{out}"
        );
        assert!(out.contains("memory held by: you"), "{out}");

        let (out, _) = call(
            &tools,
            "project_update",
            json!({"id": 2, "archived": true, "name": "notes"}),
        )
        .await;
        assert!(
            out.contains("#2 notes") && out.contains("archived"),
            "{out}"
        );
        let (out, _) = call(&tools, "project_list", json!({})).await;
        assert!(out.contains("#1 alpha") && !out.contains("notes"), "{out}");
        assert!(out.contains("running 0, waiting 0, worktrees 0"), "{out}");
        let (out, err) = call(&tools, "project_list", json!({"id": 1})).await;
        assert!(!err && out.contains("run bun test"), "{out}");
        let (out, err) = call(&tools, "project_list", json!({"id": 2})).await;
        assert!(
            !err && out.contains("#2 notes") && out.contains("Project memory\n\nnone"),
            "{out}"
        );
        let (out, err) = call(
            &tools,
            "project_update",
            json!({"id": 1, "integrate": "merge"}),
        )
        .await;
        assert!(err && out.contains("local or pr"), "{out}");
        let (_, err) = call(&tools, "project_list", json!({"id": 9})).await;
        assert!(err);
        while let Ok(e) = events.try_recv() {
            assert!(
                !matches!(e, CoreEvent::Notification(_)),
                "no other notice: {e:?}"
            );
        }
    }
}
