//! OWNER: CoreIssues. Issues, comments, dependencies and the issue state machine.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context as _, bail};
use rusqlite::{OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::i18n::Msg;
use crate::{
    Core, CoreEvent, Notification, NotificationKind, notify, now_ms, projects, stats, thread,
    worker,
};

pub const STATES: &[&str] = &[
    "open",
    "queued",
    "running",
    "needs_input",
    "review",
    "done",
    "failed",
    "cancelled",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Issue {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub body: String,
    pub acceptance: String,
    pub priority: i64,
    pub labels: Vec<String>,
    pub state: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub pr_url: Option<String>,
    pub github_number: Option<i64>,
    pub cost_usd: f64,
    /// provider/id of the current attempt.
    pub model: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub deps: Vec<i64>,
    /// Parked worker thread the next run continues (needs_input/review).
    #[serde(default)]
    pub resume_thread: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IssueInput {
    pub project_id: i64,
    pub title: String,
    pub body: String,
    pub acceptance: String,
    pub priority: i64,
    pub labels: Vec<String>,
    pub deps: Vec<i64>,
    pub max_attempts: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Comment {
    pub id: i64,
    pub issue_id: i64,
    /// user|agent|github
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct IssueThread {
    pub id: i64,
    /// worker|review
    pub kind: String,
    pub created_at: i64,
}

const COLUMNS: &str = "id, project_id, title, body, acceptance, priority, labels, state, attempts, max_attempts, branch, worktree, pr_url, github_number, cost_usd, model, created_at, started_at, finished_at, resume_thread";

fn from_row(r: &Row) -> rusqlite::Result<Issue> {
    let labels: String = r.get(6)?;
    Ok(Issue {
        id: r.get(0)?,
        project_id: r.get(1)?,
        title: r.get(2)?,
        body: r.get(3)?,
        acceptance: r.get(4)?,
        priority: r.get(5)?,
        labels: serde_json::from_str(&labels).unwrap_or_default(),
        state: r.get(7)?,
        attempts: r.get(8)?,
        max_attempts: r.get(9)?,
        branch: r.get(10)?,
        worktree: r.get(11)?,
        pr_url: r.get(12)?,
        github_number: r.get(13)?,
        cost_usd: r.get(14)?,
        model: r.get(15)?,
        created_at: r.get(16)?,
        started_at: r.get(17)?,
        finished_at: r.get(18)?,
        resume_thread: r.get(19)?,
        deps: Vec::new(),
    })
}

fn load_deps(c: &rusqlite::Connection, issue_id: i64) -> rusqlite::Result<Vec<i64>> {
    let mut st = c.prepare_cached(
        "SELECT depends_on FROM issue_deps WHERE issue_id = ?1 ORDER BY depends_on",
    )?;
    st.query_map([issue_id], |r| r.get(0))?.collect()
}

pub fn list(core: &Core, project_id: i64) -> anyhow::Result<Vec<Issue>> {
    core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT {COLUMNS} FROM issues WHERE project_id = ?1 ORDER BY id"
        ))?;
        let mut issues: Vec<Issue> = st
            .query_map([project_id], from_row)?
            .collect::<rusqlite::Result<_>>()?;
        let mut deps: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut st = c.prepare(
            "SELECT d.issue_id, d.depends_on FROM issue_deps d JOIN issues i ON i.id = d.issue_id
             WHERE i.project_id = ?1 ORDER BY d.depends_on",
        )?;
        for row in st.query_map([project_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (i, d) = row?;
            deps.entry(i).or_default().push(d);
        }
        for issue in &mut issues {
            issue.deps = deps.remove(&issue.id).unwrap_or_default();
        }
        Ok(issues)
    })
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Issue> {
    core.db
        .with(|c| {
            let mut issue = c.query_row(
                &format!("SELECT {COLUMNS} FROM issues WHERE id = ?1"),
                [id],
                from_row,
            )?;
            issue.deps = load_deps(c, id)?;
            Ok(issue)
        })
        .with_context(|| format!("issue {id}"))
}

/// Replaces the issue's deps, rejecting cross-project deps and cycles.
fn set_deps(
    c: &rusqlite::Connection,
    issue_id: i64,
    project_id: i64,
    deps: &[i64],
) -> anyhow::Result<()> {
    for &d in deps {
        if d == issue_id {
            bail!("issue {issue_id} cannot depend on itself");
        }
        let p: Option<i64> = c
            .query_row("SELECT project_id FROM issues WHERE id = ?1", [d], |r| {
                r.get(0)
            })
            .optional()?;
        if p != Some(project_id) {
            bail!("dependency {d} is not an issue of project {project_id}");
        }
    }
    c.execute("DELETE FROM issue_deps WHERE issue_id = ?1", [issue_id])?;
    for &d in deps {
        c.execute(
            "INSERT OR IGNORE INTO issue_deps (issue_id, depends_on) VALUES (?1, ?2)",
            (issue_id, d),
        )?;
    }
    // Cycle check: walk dependencies from issue_id; reaching it again means a cycle.
    let mut stack: Vec<i64> = deps.to_vec();
    let mut seen = std::collections::HashSet::new();
    while let Some(n) = stack.pop() {
        if n == issue_id {
            bail!("dependency cycle through issue {issue_id}");
        }
        if seen.insert(n) {
            stack.extend(load_deps(c, n)?);
        }
    }
    Ok(())
}

/// Creates an issue in state `open`.
pub fn create(core: &Core, input: &IssueInput) -> anyhow::Result<Issue> {
    if input.title.trim().is_empty() {
        bail!("issue title is empty");
    }
    let id = core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO issues (project_id, title, body, acceptance, priority, labels, max_attempts, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                input.project_id,
                input.title.trim(),
                input.body,
                input.acceptance,
                input.priority,
                serde_json::to_string(&input.labels)?,
                input.max_attempts.unwrap_or(3).max(1),
                now_ms()
            ],
        )?;
        let id = tx.last_insert_rowid();
        set_deps(&tx, id, input.project_id, &input.deps)?;
        tx.commit()?;
        Ok(id)
    })?;
    after_change(core, id, input.project_id, None, "open");
    get(core, id)
}

/// Edits content, priority, labels and deps (`project_id` is ignored).
pub fn update(core: &Core, id: i64, input: &IssueInput) -> anyhow::Result<Issue> {
    if input.title.trim().is_empty() {
        bail!("issue title is empty");
    }
    let issue = get(core, id)?;
    core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE issues SET title = ?2, body = ?3, acceptance = ?4, priority = ?5, labels = ?6, max_attempts = ?7 WHERE id = ?1",
            rusqlite::params![
                id,
                input.title.trim(),
                input.body,
                input.acceptance,
                input.priority,
                serde_json::to_string(&input.labels)?,
                input.max_attempts.unwrap_or(issue.max_attempts).max(1)
            ],
        )?;
        set_deps(&tx, id, issue.project_id, &input.deps)?;
        tx.commit()?;
        Ok(())
    })?;
    core.emit(CoreEvent::IssueChanged {
        issue_id: id,
        project_id: issue.project_id,
        state: issue.state.clone(),
    });
    get(core, id)
}

/// Refuses while running; removes the worktree (the branch stays).
pub fn delete(core: &Core, id: i64) -> anyhow::Result<()> {
    let issue = get(core, id)?;
    if issue.state == "running" {
        bail!("issue {id} is running; cancel it first");
    }
    if let Ok(project) = projects::get(core, issue.project_id) {
        worker::remove_worktree(&project, &issue);
    }
    core.db.with(|c| {
        c.execute("DELETE FROM issues WHERE id = ?1", [id])?;
        Ok(())
    })?;
    crate::memory::fire_logged(core, "issue", id, &["closed"]);
    core.emit(CoreEvent::IssueChanged {
        issue_id: id,
        project_id: issue.project_id,
        state: "deleted".into(),
    });
    if let Err(e) = notify::refresh_badge(core) {
        tracing::warn!("refresh_badge: {e:#}");
    }
    Ok(())
}

pub fn comments(core: &Core, issue_id: i64) -> anyhow::Result<Vec<Comment>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, issue_id, author, body, created_at FROM issue_comments WHERE issue_id = ?1 ORDER BY id",
        )?;
        let rows = st.query_map([issue_id], |r| {
            Ok(Comment { id: r.get(0)?, issue_id: r.get(1)?, author: r.get(2)?, body: r.get(3)?, created_at: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// author: user|agent|github
pub fn add_comment(
    core: &Core,
    issue_id: i64,
    author: &str,
    body: &str,
) -> anyhow::Result<Comment> {
    if !matches!(author, "user" | "agent" | "github") {
        bail!("unknown comment author {author}");
    }
    let created_at = now_ms();
    let (id, project_id, state) = core.db.with(|c| {
        c.execute(
            "INSERT INTO issue_comments (issue_id, author, body, created_at) VALUES (?1, ?2, ?3, ?4)",
            (issue_id, author, body, created_at),
        )?;
        let id = c.last_insert_rowid();
        let (p, s) = c.query_row("SELECT project_id, state FROM issues WHERE id = ?1", [issue_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok((id, p, s))
    })?;
    core.emit(CoreEvent::IssueChanged {
        issue_id,
        project_id,
        state,
    });
    Ok(Comment {
        id,
        issue_id,
        author: author.into(),
        body: body.into(),
        created_at,
    })
}

pub fn threads(core: &Core, issue_id: i64) -> anyhow::Result<Vec<IssueThread>> {
    core.db.with(|c| {
        let mut st =
            c.prepare("SELECT id, kind, created_at FROM threads WHERE issue_id = ?1 ORDER BY id")?;
        let rows = st.query_map([issue_id], |r| {
            Ok(IssueThread {
                id: r.get(0)?,
                kind: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

/// Allowed state machine edges.
pub fn can_transition(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("open", "queued" | "cancelled")
            | ("queued", "running" | "open" | "cancelled")
            // running -> queued: retry after a failed attempt, or requeue after a crash
            | ("running", "needs_input" | "review" | "queued" | "failed" | "cancelled")
            | ("needs_input", "queued" | "cancelled")
            // review -> queued: the user asked for changes
            | ("review", "done" | "queued" | "failed" | "cancelled")
            | ("failed", "queued" | "cancelled")
            | ("cancelled", "open" | "queued")
    )
}

/// Moves `id` to `to`. With `expect`, only when the current state equals it (returns false otherwise);
/// without, any valid edge. Invalid edges are errors.
pub fn transition(core: &Core, id: i64, expect: Option<&str>, to: &str) -> anyhow::Result<bool> {
    let now = now_ms();
    let changed = core.db.with(|c| {
        let tx = c.transaction()?;
        let (project_id, from): (i64, String) = tx.query_row(
            "SELECT project_id, state FROM issues WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if expect.is_some_and(|e| e != from) {
            return Ok(None);
        }
        if !can_transition(&from, to) {
            bail!("issue {id}: invalid transition {from} -> {to}");
        }
        tx.execute("UPDATE issues SET state = ?2 WHERE id = ?1", (id, to))?;
        match to {
            "running" => {
                tx.execute(
                    "UPDATE issues SET started_at = ?2, finished_at = NULL WHERE id = ?1",
                    (id, now),
                )?;
            }
            "done" | "failed" | "cancelled" => {
                tx.execute(
                    "UPDATE issues SET finished_at = ?2, resume_thread = NULL WHERE id = ?1",
                    (id, now),
                )?;
            }
            _ => {}
        }
        tx.commit()?;
        Ok(Some((project_id, from)))
    })?;
    let Some((project_id, from)) = changed else {
        return Ok(false);
    };
    after_change(core, id, project_id, Some(&from), to);
    Ok(true)
}

fn after_change(core: &Core, id: i64, project_id: i64, from: Option<&str>, to: &str) {
    // `done` is only reached by merging (approve), so it is also `merged`.
    let events: &[&str] = match to {
        "done" => &["done", "merged", "closed"],
        "failed" | "cancelled" => &["closed"],
        _ => &[],
    };
    crate::memory::fire_logged(core, "issue", id, events);
    if let Err(e) = stats::record_issue_transition(core, id, project_id, from, to) {
        tracing::warn!("record_issue_transition: {e:#}");
    }
    core.emit(CoreEvent::IssueChanged {
        issue_id: id,
        project_id,
        state: to.into(),
    });
    if let Err(e) = notify::refresh_badge(core) {
        tracing::warn!("refresh_badge: {e:#}");
    }
}

/// open|cancelled -> queued.
pub fn queue(core: &Core, id: i64) -> anyhow::Result<()> {
    transition(core, id, None, "queued").map(drop)
}

/// failed|cancelled -> queued with a fresh attempt budget.
pub fn retry(core: &Core, id: i64) -> anyhow::Result<()> {
    let issue = get(core, id)?;
    if !matches!(issue.state.as_str(), "failed" | "cancelled") {
        bail!(
            "issue {id} is {}; only failed or cancelled issues can be retried",
            issue.state
        );
    }
    core.db.with(|c| {
        c.execute(
            "UPDATE issues SET attempts = 0, resume_thread = NULL WHERE id = ?1",
            [id],
        )?;
        Ok(())
    })?;
    transition(core, id, Some(&issue.state), "queued").map(drop)
}

/// The user's reply to a question (needs_input) or change request (review): stored as a comment,
/// appended to the parked worker thread, and the issue goes back to the queue to resume that thread.
pub async fn answer(core: &Core, issue_id: i64, text: &str) -> anyhow::Result<()> {
    let issue = get(core, issue_id)?;
    if !matches!(issue.state.as_str(), "needs_input" | "review") {
        bail!("issue {issue_id} is {}; nothing to answer", issue.state);
    }
    add_comment(core, issue_id, "user", text)?;
    if let Some(t) = issue.resume_thread {
        let msg = router::Message::User {
            content: vec![router::Content::Text { text: text.into() }],
            timestamp: now_ms(),
        };
        thread::append_message(core, t, &msg)?;
    }
    transition(core, issue_id, Some(&issue.state), "queued").map(drop)
}

/// Merges the reviewed branch (local `git merge --no-ff`, or `gh pr merge` when a PR exists) -> done.
pub async fn approve(core: &Core, issue_id: i64) -> anyhow::Result<()> {
    let issue = get(core, issue_id)?;
    if issue.state != "review" {
        bail!(
            "issue {issue_id} is {}; only issues in review can be approved",
            issue.state
        );
    }
    let project = projects::get(core, issue.project_id)?;
    let branch = issue
        .branch
        .clone()
        .with_context(|| format!("issue {issue_id} has no branch"))?;
    let repo = Path::new(&project.path);
    if let Some(pr) = &issue.pr_url {
        worker::cmd(repo, "gh", &["pr", "merge", pr, "--merge"]).await?;
    } else {
        let head = worker::git(repo, &["symbolic-ref", "--short", "HEAD"])?;
        if head != project.default_branch {
            bail!(
                "{} has {head} checked out; switch it to {} to merge",
                project.path,
                project.default_branch
            );
        }
        let msg = format!("Merge issue #{issue_id}: {}", issue.title);
        if let Err(e) = worker::git(repo, &["merge", "--no-ff", "-m", &msg, &branch]) {
            let _ = worker::git(repo, &["merge", "--abort"]);
            return Err(e.context(format!("merging {branch}")));
        }
    }
    worker::remove_worktree(&project, &issue);
    if issue.pr_url.is_none() {
        let _ = worker::git(repo, &["branch", "-d", &branch]);
    }
    transition(core, issue_id, Some("review"), "done")?;
    let lang = crate::i18n::lang(core);
    notify::send(
        core,
        Notification {
            kind: NotificationKind::IssueDone,
            title: Msg::IssueMerged {
                id: issue_id,
                title: &issue.title,
            }
            .text(lang),
            body: Msg::IssueMergedBody {
                branch: &branch,
                into: &project.default_branch,
                cost: issue.cost_usd,
            }
            .text(lang),
            link: Some(format!("harness://issue/{issue_id}")),
            issue_id: Some(issue_id),
            bot_id: project.bot_id,
        },
    )
    .await
}

/// Any non-terminal state -> cancelled. A running worker notices via IssueChanged and stops.
pub async fn cancel(core: &Core, issue_id: i64) -> anyhow::Result<()> {
    let issue = get(core, issue_id)?;
    transition(core, issue_id, Some(&issue.state), "cancelled")?;
    if issue.state != "running"
        && let Ok(project) = projects::get(core, issue.project_id)
    {
        worker::remove_worktree(&project, &issue);
    }
    Ok(())
}

/// Branch vs default branch, including uncommitted work in a live worktree.
pub async fn diff(core: &Core, issue_id: i64) -> anyhow::Result<String> {
    let issue = get(core, issue_id)?;
    let project = projects::get(core, issue.project_id)?;
    if let Some(wt) = issue.worktree.as_deref().filter(|w| Path::new(w).is_dir()) {
        let base = worker::git(
            Path::new(wt),
            &["merge-base", &project.default_branch, "HEAD"],
        )?;
        return worker::git_raw(Path::new(wt), &["diff", &base]);
    }
    match &issue.branch {
        Some(b) => worker::git_raw(
            Path::new(&project.path),
            &["diff", &format!("{}...{b}", project.default_branch)],
        ),
        None => Ok(String::new()),
    }
}

/// Unchecked `- [ ]` items with their nearest `###` heading.
pub fn parse_roadmap(markdown: &str) -> Vec<(String, Option<String>)> {
    let mut heading = None;
    let mut out = Vec::new();
    for line in markdown.lines() {
        let t = line.trim_start();
        if let Some(h) = t.strip_prefix("### ") {
            heading = Some(h.trim().to_string());
        } else if t.starts_with("## ") || t.starts_with("# ") {
            heading = None;
        } else if let Some(item) = t
            .strip_prefix("- [ ] ")
            .or_else(|| t.strip_prefix("* [ ] "))
        {
            let title = item.trim();
            if !title.is_empty() {
                out.push((title.to_string(), heading.clone()));
            }
        }
    }
    out
}

/// Each unchecked roadmap item becomes an `open` issue labeled by its `###` heading.
/// Idempotent by title within the project. Returns the created ids.
pub fn import_roadmap(
    core: &Core,
    project_id: i64,
    markdown_path: &Path,
) -> anyhow::Result<Vec<i64>> {
    let md = std::fs::read_to_string(markdown_path)
        .with_context(|| format!("reading {}", markdown_path.display()))?;
    let existing: std::collections::HashSet<String> = list(core, project_id)?
        .into_iter()
        .map(|i| i.title)
        .collect();
    let mut created = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (title, heading) in parse_roadmap(&md) {
        if existing.contains(&title) || !seen.insert(title.clone()) {
            continue;
        }
        let input = IssueInput {
            project_id,
            title,
            labels: heading.into_iter().collect(),
            ..Default::default()
        };
        created.push(create(core, &input)?.id);
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use router::ScriptedLlm;

    use super::*;
    use crate::projects::tests::{core_with, temp_repo, test_project};

    #[test]
    fn transitions_are_validated() {
        assert!(can_transition("open", "queued"));
        assert!(can_transition("queued", "running"));
        assert!(can_transition("running", "needs_input"));
        assert!(can_transition("running", "review"));
        assert!(can_transition("needs_input", "queued"));
        assert!(can_transition("review", "done"));
        assert!(!can_transition("open", "running"));
        assert!(!can_transition("open", "done"));
        assert!(!can_transition("done", "queued"));
        assert!(!can_transition("needs_input", "running"));
        assert!(!can_transition("queued", "review"));

        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(Arc::new(ScriptedLlm::default()), tmp.path());
        let p = test_project(&core, repo.path());
        let i = create(
            &core,
            &IssueInput {
                project_id: p.id,
                title: "a".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(transition(&core, i.id, None, "running").is_err());
        assert!(!transition(&core, i.id, Some("queued"), "running").unwrap());
        queue(&core, i.id).unwrap();
        assert!(transition(&core, i.id, Some("queued"), "running").unwrap());
        assert_eq!(get(&core, i.id).unwrap().state, "running");
        let n: i64 = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM issue_transitions WHERE issue_id = ?1",
                    [i.id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn deps_reject_cycles() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(Arc::new(ScriptedLlm::default()), tmp.path());
        let p = test_project(&core, repo.path());
        let a = create(
            &core,
            &IssueInput {
                project_id: p.id,
                title: "a".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let b = create(
            &core,
            &IssueInput {
                project_id: p.id,
                title: "b".into(),
                deps: vec![a.id],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(b.deps, vec![a.id]);
        let cyc = IssueInput {
            project_id: p.id,
            title: "a".into(),
            deps: vec![b.id],
            ..Default::default()
        };
        assert!(update(&core, a.id, &cyc).is_err());
        assert!(get(&core, a.id).unwrap().deps.is_empty());
        assert_eq!(list(&core, p.id).unwrap()[1].deps, vec![a.id]);
    }

    #[test]
    fn roadmap_import_is_idempotent_with_heading_labels() {
        let md = "# Roadmap\n\n### M0 Base\n\n- [ ] scaffold\n- [x] done already\n- [ ] schema\n  - [ ] nested item\n\n### M1 Router\n\n- [ ] catalog\n- [X] also done\n\n## Other\n\n- [ ] no heading\n";
        assert_eq!(
            parse_roadmap(md),
            vec![
                ("scaffold".to_string(), Some("M0 Base".to_string())),
                ("schema".to_string(), Some("M0 Base".to_string())),
                ("nested item".to_string(), Some("M0 Base".to_string())),
                ("catalog".to_string(), Some("M1 Router".to_string())),
                ("no heading".to_string(), None),
            ]
        );

        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(Arc::new(ScriptedLlm::default()), tmp.path());
        let p = test_project(&core, repo.path());
        let path = tmp.path().join("roadmap.md");
        std::fs::write(&path, md).unwrap();
        let first = import_roadmap(&core, p.id, &path).unwrap();
        assert_eq!(first.len(), 5);
        let second = import_roadmap(&core, p.id, &path).unwrap();
        assert!(second.is_empty());
        let issues = list(&core, p.id).unwrap();
        assert_eq!(issues.len(), 5);
        assert_eq!(issues[0].labels, vec!["M0 Base".to_string()]);
        assert_eq!(issues[3].title, "catalog");
        assert_eq!(issues[3].labels, vec!["M1 Router".to_string()]);
        assert!(issues[4].labels.is_empty());
        assert!(issues.iter().all(|i| i.state == "open"));
    }
}
