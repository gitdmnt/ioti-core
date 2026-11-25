//! OWNER: CoreIssues. Projects: a local git repo plus how to work on it.

use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, bail};
use rusqlite::Row;
use serde::{Deserialize, Serialize};

use crate::{Core, now_ms};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Project {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub path: String,
    #[serde(default = "default_branch")]
    pub default_branch: String,
    #[serde(default)]
    pub test_cmd: Option<String>,
    #[serde(default)]
    pub lint_cmd: Option<String>,
    /// Lead bot.
    #[serde(default)]
    pub bot_id: Option<i64>,
    /// provider/id; None = lead bot's model.
    #[serde(default)]
    pub worker_model: Option<String>,
    #[serde(default)]
    pub budget_usd: Option<f64>,
    #[serde(default = "default_concurrency")]
    pub concurrency: i64,
    #[serde(default)]
    pub github_repo: Option<String>,
    #[serde(default)]
    pub github_label: Option<String>,
    #[serde(default)]
    pub created_at: i64,
}

fn default_branch() -> String {
    "main".into()
}

fn default_concurrency() -> i64 {
    1
}

const COLUMNS: &str = "id, name, path, default_branch, test_cmd, lint_cmd, bot_id, worker_model, budget_usd, concurrency, github_repo, github_label, created_at";

fn from_row(r: &Row) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get(0)?,
        name: r.get(1)?,
        path: r.get(2)?,
        default_branch: r.get(3)?,
        test_cmd: r.get(4)?,
        lint_cmd: r.get(5)?,
        bot_id: r.get(6)?,
        worker_model: r.get(7)?,
        budget_usd: r.get(8)?,
        concurrency: r.get(9)?,
        github_repo: r.get(10)?,
        github_label: r.get(11)?,
        created_at: r.get(12)?,
    })
}

/// Empty strings from forms mean "unset".
fn normalize(p: &Project) -> Project {
    let opt = |s: &Option<String>| {
        s.as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    Project {
        test_cmd: opt(&p.test_cmd),
        lint_cmd: opt(&p.lint_cmd),
        worker_model: opt(&p.worker_model),
        github_repo: opt(&p.github_repo),
        github_label: opt(&p.github_label),
        ..p.clone()
    }
}

fn validate(p: &Project) -> anyhow::Result<()> {
    if p.name.trim().is_empty() {
        bail!("project name is empty");
    }
    if p.concurrency < 1 {
        bail!("concurrency must be at least 1");
    }
    let path = Path::new(&p.path);
    if !path.is_dir() {
        bail!("{} is not a directory", p.path);
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()?;
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != "true" {
        bail!("{} is not a git repository", p.path);
    }
    let branch = format!("refs/heads/{}", p.default_branch);
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--verify", "--quiet", &branch])
        .output()?;
    if !out.status.success() {
        bail!("branch {} does not exist in {}", p.default_branch, p.path);
    }
    Ok(())
}

pub fn list(core: &Core) -> anyhow::Result<Vec<Project>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!("SELECT {COLUMNS} FROM projects ORDER BY id"))?;
        Ok(st
            .query_map([], from_row)?
            .collect::<rusqlite::Result<_>>()?)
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

/// `id` and `created_at` are ignored.
pub fn create(core: &Core, p: &Project) -> anyhow::Result<Project> {
    let p = normalize(p);
    validate(&p)?;
    let id = core.db.with(|c| {
        c.execute(
            "INSERT INTO projects (name, path, default_branch, test_cmd, lint_cmd, bot_id, worker_model, budget_usd, concurrency, github_repo, github_label, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                p.name, p.path, p.default_branch, p.test_cmd, p.lint_cmd, p.bot_id, p.worker_model, p.budget_usd,
                p.concurrency, p.github_repo, p.github_label, now_ms()
            ],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    get(core, id)
}

pub fn update(core: &Core, p: &Project) -> anyhow::Result<Project> {
    let p = normalize(p);
    validate(&p)?;
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE projects SET name = ?2, path = ?3, default_branch = ?4, test_cmd = ?5, lint_cmd = ?6, bot_id = ?7,
               worker_model = ?8, budget_usd = ?9, concurrency = ?10, github_repo = ?11, github_label = ?12, budget_hold = 0
             WHERE id = ?1",
            rusqlite::params![
                p.id, p.name, p.path, p.default_branch, p.test_cmd, p.lint_cmd, p.bot_id, p.worker_model, p.budget_usd,
                p.concurrency, p.github_repo, p.github_label
            ],
        )?)
    })?;
    if n == 0 {
        bail!("project {} not found", p.id);
    }
    get(core, p.id)
}

/// Refuses while any of its issues is running. Issues cascade.
pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        let running: i64 = c.query_row(
            "SELECT COUNT(*) FROM issues WHERE project_id = ?1 AND state = 'running'",
            [id],
            |r| r.get(0),
        )?;
        if running > 0 {
            bail!("project {id} has running issues; cancel them first");
        }
        c.execute("DELETE FROM projects WHERE id = ?1", [id])?;
        Ok(())
    })
}

/// Summed request cost of the project's issues (budget gate).
pub fn spent_usd(core: &Core, id: i64) -> anyhow::Result<f64> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT COALESCE(SUM(cost_total), 0) FROM requests WHERE issue_id IN (SELECT id FROM issues WHERE project_id = ?1)",
            [id],
            |r| r.get(0),
        )?)
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    use router::{Catalog, Llm, Model, ModelCost, ScriptedLlm};

    use super::*;

    pub fn sh(dir: &Path, cmd: &str) {
        let ok = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{cmd}");
    }

    /// A temp git repo with one commit on `main`.
    pub fn temp_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh(
            dir.path(),
            "git init -q -b main && git config user.name t && git config user.email t@t && echo hi > README.md && git add -A && git commit -qm init",
        );
        dir
    }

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

    pub fn test_project(core: &Core, repo: &Path) -> Project {
        create(
            core,
            &Project {
                name: "p".into(),
                path: repo.to_string_lossy().into(),
                default_branch: "main".into(),
                worker_model: Some("test/m".into()),
                concurrency: 1,
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn create_validates_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let core = core_with(Arc::new(ScriptedLlm::default()), tmp.path());
        let bad = Project {
            name: "x".into(),
            path: tmp.path().to_string_lossy().into(),
            concurrency: 1,
            ..Default::default()
        };
        assert!(create(&core, &bad).is_err());

        let repo = temp_repo();
        let p = test_project(&core, repo.path());
        assert_eq!(get(&core, p.id).unwrap().name, "p");
        let p2 = update(
            &core,
            &Project {
                test_cmd: Some(" ".into()),
                concurrency: 2,
                ..p.clone()
            },
        )
        .unwrap();
        assert_eq!(p2.test_cmd, None);
        assert_eq!(p2.concurrency, 2);
        assert_eq!(list(&core).unwrap().len(), 1);
        delete(&core, p.id).unwrap();
        assert!(list(&core).unwrap().is_empty());
    }
}
