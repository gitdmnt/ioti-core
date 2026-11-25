//! OWNER: CoreProjects. A project is a named place to work: a git repository, its default branch, how tasks
//! are integrated into it, and what a new worktree carries over (docs/design-projects.md).

use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, bail};
use rusqlite::{OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::worktree::git;
use crate::{Core, now_ms};

pub const INTEGRATE: [&str; 2] = ["local", "pr"];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Project {
    pub id: i64,
    pub name: String,
    /// Canonical git toplevel.
    pub path: String,
    pub default_branch: String,
    /// Default way to integrate a task: `local` (rebase and fast-forward) or `pr`.
    pub integrate: String,
    /// Remote to push to (`origin` when it existed at registration).
    pub remote: Option<String>,
    /// `owner/name`, detected from the remote URL.
    pub github_repo: Option<String>,
    /// Relative paths cloned into a new worktree; empty = detected.
    pub carry: Vec<String>,
    /// The bot that holds the project memory.
    pub bot_id: Option<i64>,
    pub archived_at: Option<i64>,
    pub created_at: i64,
}

/// A project with the counts the settings list shows.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProjectRow {
    #[serde(flatten)]
    pub project: Project,
    /// Tasks that are queued, thinking or working.
    pub running_tasks: i64,
    /// Tasks not started yet (`waiting`).
    pub waiting_tasks: i64,
    /// Tasks that hold a worktree.
    pub worktrees: i64,
    /// Branches left behind: tasks whose worktree is gone but whose branch is not.
    pub branches: i64,
}

/// What `check` found at a path, without registering it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Check {
    /// `ok`: registers as it is. `init`: registers after `git init`. `refused`: see `reason`.
    pub status: String,
    pub reason: Option<String>,
    /// The path that would be registered (the git toplevel).
    pub path: Option<String>,
    /// The name it would get.
    pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Created {
    pub project: Project,
    /// True when the directory was not a repository and `git init` ran.
    pub initialized: bool,
}

/// Fields `update` changes; `None` leaves the field as it is.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Patch {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub integrate: Option<String>,
    #[serde(default)]
    pub carry: Option<Vec<String>>,
    /// Sets or clears `archived_at`.
    #[serde(default)]
    pub archived: Option<bool>,
}

const COLUMNS: &str = "id, name, path, default_branch, integrate, remote, github_repo, carry, bot_id, archived_at, created_at";

fn from_row(r: &Row) -> rusqlite::Result<Project> {
    let carry: String = r.get(7)?;
    Ok(Project {
        id: r.get(0)?,
        name: r.get(1)?,
        path: r.get(2)?,
        default_branch: r.get(3)?,
        integrate: r.get(4)?,
        remote: r.get(5)?,
        github_repo: r.get(6)?,
        carry: serde_json::from_str(&carry).unwrap_or_default(),
        bot_id: r.get(8)?,
        archived_at: r.get(9)?,
        created_at: r.get(10)?,
    })
}

/// Every project, archived ones included.
pub fn list(core: &Core) -> anyhow::Result<Vec<Project>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!("SELECT {COLUMNS} FROM projects ORDER BY id"))?;
        Ok(st
            .query_map([], from_row)?
            .collect::<rusqlite::Result<_>>()?)
    })
}

/// `list` with the task and worktree counts.
/// ponytail: the counts come from the tasks table; branches made outside the harness are not counted.
pub fn rows(core: &Core) -> anyhow::Result<Vec<ProjectRow>> {
    let projects = list(core)?;
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT COALESCE(SUM(status IN ('queued', 'thinking', 'working')), 0),
                    COALESCE(SUM(status = 'waiting'), 0),
                    COALESCE(SUM(worktree IS NOT NULL), 0),
                    COALESCE(SUM(worktree IS NULL AND branch IS NOT NULL), 0)
             FROM tasks WHERE project_id = ?1",
        )?;
        projects
            .into_iter()
            .map(|project| {
                let (running_tasks, waiting_tasks, worktrees, branches) = st
                    .query_row([project.id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?;
                Ok(ProjectRow {
                    project,
                    running_tasks,
                    waiting_tasks,
                    worktrees,
                    branches,
                })
            })
            .collect()
    })
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Project> {
    core.db
        .with(|c| {
            Ok(c.query_row(
                &format!("SELECT {COLUMNS} FROM projects WHERE id = ?1"),
                [id],
                from_row,
            )?)
        })
        .with_context(|| format!("project {id}"))
}

fn by_path(core: &Core, path: &str) -> anyhow::Result<Option<Project>> {
    core.db.with(|c| {
        Ok(c.query_row(
            &format!("SELECT {COLUMNS} FROM projects WHERE path = ?1"),
            [path],
            from_row,
        )
        .optional()?)
    })
}

/// A repository as found on disk.
struct Found {
    toplevel: PathBuf,
    default_branch: String,
    remote: Option<String>,
    github_repo: Option<String>,
}

/// `owner/name` of a GitHub remote URL (https, ssh or scp form).
pub fn github_repo_of(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = [
        "https://github.com/",
        "http://github.com/",
        "ssh://git@github.com/",
        "git://github.com/",
        "git@github.com:",
    ]
    .iter()
    .find_map(|p| url.strip_prefix(p))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, name) = rest.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .then(|| format!("{owner}/{name}"))
}

/// Looks at `path` and resolves the repository to register. The error says why it cannot be one.
/// ponytail: the location rules (under the home, not a dot directory or `Library`) and `git init` for a
/// directory that is no repository (design 4.1 items 2 and 3, 4.3) are not here yet; such a path is refused.
fn inspect(path: &str) -> anyhow::Result<Found> {
    let path = path.trim();
    if path.is_empty() {
        bail!("the path is empty");
    }
    let dir = Path::new(path)
        .canonicalize()
        .with_context(|| format!("{path} does not exist"))?;
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let Ok(toplevel) = git(&dir, &["rev-parse", "--show-toplevel"]) else {
        bail!(
            "{} is not a git repository. Run `git init` there and make a first commit, then register it again",
            dir.display()
        );
    };
    let toplevel = PathBuf::from(toplevel).canonicalize()?;
    if git(&toplevel, &["rev-parse", "--is-bare-repository"])? == "true" {
        bail!("{} is a bare repository", toplevel.display());
    }
    // A linked worktree shares the `.git` of its main checkout.
    let common = git(
        &toplevel,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = PathBuf::from(common).canonicalize()?;
    if common != toplevel.join(".git") {
        let main = common.parent().unwrap_or(&common);
        bail!(
            "{} is a linked worktree. Register its main checkout instead: {}",
            toplevel.display(),
            main.display()
        );
    }
    let remote = git(&toplevel, &["remote"])?
        .lines()
        .any(|r| r == "origin")
        .then(|| "origin".to_string());
    let origin_head = git(
        &toplevel,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|h| h.strip_prefix("origin/").map(str::to_string));
    let default_branch = match origin_head {
        Some(b) => b,
        None => git(&toplevel, &["symbolic-ref", "--short", "HEAD"]).map_err(|_| {
            anyhow::anyhow!(
                "{} has a detached HEAD and no origin/HEAD, so its default branch is unknown. Check out the default branch first",
                toplevel.display()
            )
        })?,
    };
    let github_repo = remote
        .as_deref()
        .and_then(|r| git(&toplevel, &["remote", "get-url", r]).ok())
        .and_then(|url| github_repo_of(&url));
    Ok(Found {
        toplevel,
        default_branch,
        remote,
        github_repo,
    })
}

/// The directory name, with a number appended while another project has the name.
fn free_name(core: &Core, wanted: &str) -> anyhow::Result<String> {
    let taken = |name: &str| -> anyhow::Result<bool> {
        core.db.with(|c| {
            Ok(
                c.query_row("SELECT 1 FROM projects WHERE name = ?1", [name], |_| Ok(()))
                    .optional()?
                    .is_some(),
            )
        })
    };
    if !taken(wanted)? {
        return Ok(wanted.to_string());
    }
    for n in 2.. {
        let name = format!("{wanted}-{n}");
        if !taken(&name)? {
            return Ok(name);
        }
    }
    unreachable!()
}

fn dir_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into())
}

/// Validates `path` without registering it.
pub fn check(core: &Core, path: &str) -> anyhow::Result<Check> {
    Ok(match inspect(path) {
        Ok(found) => {
            let path = found.toplevel.to_string_lossy().into_owned();
            let name = match by_path(core, &path)? {
                Some(p) => p.name,
                None => free_name(core, &dir_name(&found.toplevel))?,
            };
            Check {
                status: "ok".into(),
                reason: None,
                path: Some(path),
                name: Some(name),
            }
        }
        Err(e) => Check {
            status: "refused".into(),
            reason: Some(format!("{e:#}")),
            path: None,
            name: None,
        },
    })
}

/// Registers the repository at `path` (a subdirectory registers its toplevel). A repository that is
/// already registered is returned as it is, so calling this again is safe. `bot_id` holds the project memory.
pub fn create(
    core: &Core,
    path: &str,
    name: Option<&str>,
    bot_id: Option<i64>,
) -> anyhow::Result<Created> {
    let found = inspect(path)?;
    let path = found.toplevel.to_string_lossy().into_owned();
    if let Some(project) = by_path(core, &path)? {
        return Ok(Created {
            project,
            initialized: false,
        });
    }
    let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => {
            let free = free_name(core, n)?;
            if free != n {
                bail!("another project is already named {n}");
            }
            free
        }
        None => free_name(core, &dir_name(&found.toplevel))?,
    };
    let id = core.db.with(|c| {
        c.execute(
            "INSERT INTO projects (name, path, default_branch, remote, github_repo, bot_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                name,
                path,
                found.default_branch,
                found.remote,
                found.github_repo,
                bot_id,
                now_ms()
            ],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    Ok(Created {
        project: get(core, id)?,
        initialized: false,
    })
}

/// A carried path stays inside the repository.
fn check_carry(paths: &[String]) -> anyhow::Result<Vec<String>> {
    paths
        .iter()
        .map(|p| p.trim().trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .map(|p| {
            let inside = Path::new(&p)
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
            if !inside {
                bail!("carry path {p:?} must be relative and stay inside the repository");
            }
            Ok(p)
        })
        .collect()
}

/// `pr` needs a GitHub remote and a logged-in `gh`.
fn check_pr(p: &Project) -> anyhow::Result<()> {
    if p.github_repo.is_none() {
        bail!(
            "project {} has no GitHub remote, so it cannot integrate by pull request",
            p.name
        );
    }
    let ok = std::process::Command::new("gh")
        .args(["auth", "status"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        bail!("`gh auth status` failed. Install the GitHub CLI and run `gh auth login` first");
    }
    Ok(())
}

/// Changes the given fields. The path cannot change.
pub fn update(core: &Core, id: i64, patch: &Patch) -> anyhow::Result<Project> {
    let mut p = get(core, id)?;
    if let Some(name) = &patch.name {
        let name = name.trim();
        if name.is_empty() {
            bail!("project name is empty");
        }
        if name != p.name && free_name(core, name)? != name {
            bail!("another project is already named {name}");
        }
        p.name = name.to_string();
    }
    if let Some(branch) = &patch.default_branch {
        let branch = branch.trim();
        let full = format!("refs/heads/{branch}");
        if git(
            Path::new(&p.path),
            &["rev-parse", "--verify", "--quiet", &full],
        )
        .is_err()
        {
            bail!("branch {branch} does not exist in {}", p.path);
        }
        p.default_branch = branch.to_string();
    }
    if let Some(integrate) = &patch.integrate {
        if !INTEGRATE.contains(&integrate.as_str()) {
            bail!("integrate must be local or pr");
        }
        if integrate == "pr" && p.integrate != "pr" {
            check_pr(&p)?;
        }
        p.integrate = integrate.clone();
    }
    if let Some(carry) = &patch.carry {
        p.carry = check_carry(carry)?;
    }
    match patch.archived {
        Some(true) if p.archived_at.is_none() => p.archived_at = Some(now_ms()),
        Some(false) => p.archived_at = None,
        _ => {}
    }
    core.db.with(|c| {
        c.execute(
            "UPDATE projects SET name = ?2, default_branch = ?3, integrate = ?4, carry = ?5, archived_at = ?6 WHERE id = ?1",
            rusqlite::params![
                id,
                p.name,
                p.default_branch,
                p.integrate,
                serde_json::to_string(&p.carry)?,
                p.archived_at
            ],
        )?;
        Ok(())
    })?;
    get(core, id)
}

/// Refuses while a task of the project is unfinished or still holds a worktree. The project's memories
/// and hooks go with it; finished tasks stay and lose their project.
pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        let (open, worktrees): (i64, i64) = c.query_row(
            "SELECT COALESCE(SUM(status IN ('waiting', 'queued', 'thinking', 'working')), 0),
                    COALESCE(SUM(worktree IS NOT NULL), 0)
             FROM tasks WHERE project_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if open > 0 {
            bail!("project {id} has {open} unfinished tasks; cancel them first");
        }
        if worktrees > 0 {
            bail!("project {id} has {worktrees} task worktrees; remove them first");
        }
        c.execute("DELETE FROM projects WHERE id = ?1", [id])?;
        Ok(())
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use router::{Catalog, Llm, Model, ModelCost, ScriptedLlm};

    use super::*;
    use crate::worktree::tests::{sh, temp_repo};

    pub fn test_model() -> Model {
        Model {
            provider: "test".into(),
            id: "m".into(),
            name: "m".into(),
            api: "anthropic-messages".into(),
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".into()],
            cost: ModelCost::default(),
            context_window: 200_000,
            max_tokens: 8_000,
            headers: Default::default(),
            kind: None,
        }
    }

    pub fn core_with(llm: Arc<dyn Llm>, data_dir: &Path) -> Arc<Core> {
        Core::open_in_memory(
            data_dir.to_path_buf(),
            llm,
            Arc::new(Catalog::from_models(vec![test_model()])),
        )
        .unwrap()
    }

    fn core() -> (Arc<Core>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        (core_with(Arc::new(ScriptedLlm::default()), tmp.path()), tmp)
    }

    #[test]
    fn create_registers_the_toplevel_once() {
        let (core, _tmp) = core();
        let repo = temp_repo();
        sh(repo.path(), "mkdir -p sub/dir");
        let top = repo.path().canonicalize().unwrap();

        let made = create(
            &core,
            &repo.path().join("sub/dir").to_string_lossy(),
            None,
            None,
        )
        .unwrap();
        let p = made.project;
        assert!(!made.initialized);
        assert_eq!(p.path, top.to_string_lossy());
        assert_eq!(p.name, top.file_name().unwrap().to_string_lossy());
        assert_eq!(
            (p.default_branch.as_str(), p.integrate.as_str()),
            ("main", "local")
        );
        assert_eq!((p.remote.clone(), p.github_repo.clone()), (None, None));
        assert!(p.carry.is_empty() && p.archived_at.is_none());

        // Registering the same repository again returns the project it already is.
        let again = create(&core, &top.to_string_lossy(), Some("other"), None).unwrap();
        assert_eq!(again.project, p);
        assert_eq!(list(&core).unwrap().len(), 1);
        assert_eq!(
            check(&core, &top.to_string_lossy()).unwrap(),
            Check {
                status: "ok".into(),
                reason: None,
                path: Some(p.path.clone()),
                name: Some(p.name.clone()),
            }
        );
    }

    #[test]
    fn create_detects_remote_and_names() {
        let (core, _tmp) = core();
        let (a, b) = (temp_repo(), temp_repo());
        sh(
            a.path(),
            "git remote add origin git@github.com:me/thing.git",
        );
        let pa = create(&core, &a.path().to_string_lossy(), Some("thing"), None)
            .unwrap()
            .project;
        assert_eq!(pa.remote.as_deref(), Some("origin"));
        assert_eq!(pa.github_repo.as_deref(), Some("me/thing"));
        // An explicit name that is taken is refused; a derived one gets a number.
        assert!(create(&core, &b.path().to_string_lossy(), Some("thing"), None).is_err());
        let dir = dir_name(&b.path().canonicalize().unwrap());
        core.db
            .with(|c| {
                c.execute("UPDATE projects SET name = ?1", [&dir])?;
                Ok(())
            })
            .unwrap();
        let pb = create(&core, &b.path().to_string_lossy(), None, None)
            .unwrap()
            .project;
        assert_eq!(pb.name, format!("{dir}-2"));
    }

    #[test]
    fn github_urls() {
        for url in [
            "https://github.com/me/thing.git",
            "https://github.com/me/thing",
            "git@github.com:me/thing.git",
            "ssh://git@github.com/me/thing.git",
        ] {
            assert_eq!(github_repo_of(url).as_deref(), Some("me/thing"), "{url}");
        }
        assert_eq!(github_repo_of("https://gitlab.com/me/thing.git"), None);
        assert_eq!(github_repo_of("/srv/git/thing.git"), None);
    }

    #[test]
    fn refuses_what_is_not_a_main_checkout() {
        let (core, tmp) = core();
        let refused = |path: &Path| {
            let c = check(&core, &path.to_string_lossy()).unwrap();
            assert_eq!(c.status, "refused", "{path:?}");
            assert!(create(&core, &path.to_string_lossy(), None, None).is_err());
            c.reason.unwrap()
        };
        assert!(refused(&tmp.path().join("missing")).contains("does not exist"));
        let plain = tempfile::tempdir().unwrap();
        assert!(refused(plain.path()).contains("not a git repository"));

        let repo = temp_repo();
        let wt = tmp.path().join("wt");
        sh(
            repo.path(),
            &format!("git worktree add -q -b side '{}'", wt.display()),
        );
        let reason = refused(&wt);
        assert!(
            reason.contains("linked worktree")
                && reason.contains(&*repo.path().canonicalize().unwrap().to_string_lossy()),
            "{reason}"
        );

        sh(repo.path(), "git checkout -q --detach");
        assert!(refused(repo.path()).contains("detached HEAD"));
        assert!(list(&core).unwrap().is_empty());
    }

    #[test]
    fn update_changes_only_the_given_fields() {
        let (core, _tmp) = core();
        let repo = temp_repo();
        sh(repo.path(), "git branch dev");
        let p = create(&core, &repo.path().to_string_lossy(), Some("p"), None)
            .unwrap()
            .project;
        let patch = |f: fn(&mut Patch)| {
            let mut patch = Patch::default();
            f(&mut patch);
            update(&core, p.id, &patch)
        };

        let q = patch(|x| x.default_branch = Some("dev".into())).unwrap();
        assert_eq!((q.name.as_str(), q.default_branch.as_str()), ("p", "dev"));
        assert!(patch(|x| x.default_branch = Some("nope".into())).is_err());
        assert!(patch(|x| x.name = Some(" ".into())).is_err());
        assert!(patch(|x| x.integrate = Some("merge".into())).is_err());
        // No GitHub remote: pull requests are not possible.
        assert!(patch(|x| x.integrate = Some("pr".into())).is_err());

        let q = patch(|x| x.carry = Some(vec!["target/".into(), " node_modules ".into()])).unwrap();
        assert_eq!(q.carry, ["target", "node_modules"]);
        assert!(patch(|x| x.carry = Some(vec!["../out".into()])).is_err());
        assert!(patch(|x| x.carry = Some(vec!["/abs".into()])).is_err());

        let q = patch(|x| x.archived = Some(true)).unwrap();
        assert!(q.archived_at.is_some());
        assert_eq!(
            patch(|x| x.name = Some("q".into())).unwrap().archived_at,
            q.archived_at
        );
        let q = patch(|x| x.archived = Some(false)).unwrap();
        assert_eq!(
            (q.name.as_str(), q.archived_at, q.carry.len()),
            ("q", None, 2)
        );
    }

    #[test]
    fn rows_count_tasks_and_delete_waits_for_them() {
        let (core, _tmp) = core();
        let repo = temp_repo();
        let p = create(&core, &repo.path().to_string_lossy(), None, None)
            .unwrap()
            .project;
        core.db
            .with(|c| {
                c.execute_batch(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'test/m', 0);
                     INSERT INTO threads(id, kind, bot_id, created_at) VALUES (1, 'task', 1, 0);
                     INSERT INTO memories(project_id, visibility, text, created_at, updated_at) VALUES (1, 'pinned', 'm', 0, 0);
                     INSERT INTO project_hooks(project_id, point, name, command, created_at) VALUES (1, 'pre_merge', 'test', 'true', 0);
                     INSERT INTO tasks(bot_id, thread_id, project_id, title, model, status, worktree, branch, created_at, updated_at) VALUES
                       (1, 1, 1, 'a', 'test/m', 'working', '/wt/1', 'harness/task-1', 0, 0),
                       (1, 1, 1, 'b', 'test/m', 'waiting', NULL, NULL, 0, 0),
                       (1, 1, 1, 'c', 'test/m', 'done', NULL, 'harness/task-3', 0, 0),
                       (1, 1, NULL, 'd', 'test/m', 'queued', NULL, NULL, 0, 0);",
                )?;
                Ok(())
            })
            .unwrap();
        let rows = rows(&core).unwrap();
        let r = &rows[0];
        assert_eq!(r.project, p);
        assert_eq!(
            (r.running_tasks, r.waiting_tasks, r.worktrees, r.branches),
            (1, 1, 1, 1)
        );
        // The counts sit beside the project's own fields.
        let json = serde_json::to_value(r).unwrap();
        assert_eq!(
            (&json["name"], &json["running_tasks"]),
            (&serde_json::json!(p.name), &serde_json::json!(1))
        );

        assert!(delete(&core, p.id).is_err(), "unfinished tasks");
        core.db
            .with(|c| Ok(c.execute("UPDATE tasks SET status = 'done' WHERE project_id = 1", [])?))
            .unwrap();
        assert!(delete(&core, p.id).is_err(), "a worktree is left");
        core.db
            .with(|c| Ok(c.execute("UPDATE tasks SET worktree = NULL", [])?))
            .unwrap();
        delete(&core, p.id).unwrap();
        let left: (i64, i64, i64) = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT COUNT(*) FROM tasks WHERE project_id IS NULL), (SELECT COUNT(*) FROM memories),
                            (SELECT COUNT(*) FROM project_hooks)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!(left, (4, 0, 0), "tasks stay, memory and hooks go");
    }
}
