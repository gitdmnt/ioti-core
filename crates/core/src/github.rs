//! OWNER: CoreIssues. GitHub via the `gh` CLI: label import, comment mirroring, PRs.

use std::path::Path;

use serde::Deserialize;

use crate::issues::{self, IssueInput};
use crate::projects::{self, Project};
use crate::{Core, worker};

#[derive(Debug, Deserialize, PartialEq)]
pub struct GhIssue {
    pub number: i64,
    pub title: String,
    #[serde(default)]
    pub body: String,
}

/// Parses `gh issue list --json number,title,body`.
pub fn parse_issue_list(json: &str) -> anyhow::Result<Vec<GhIssue>> {
    Ok(serde_json::from_str(json)?)
}

/// Imports open issues carrying the project's `github_label` as queued issues (idempotent by number).
pub async fn import_issues(core: &Core, project: &Project) -> anyhow::Result<Vec<i64>> {
    let (Some(repo), Some(label)) = (&project.github_repo, &project.github_label) else {
        return Ok(Vec::new());
    };
    let json = worker::cmd(
        Path::new(&project.path),
        "gh",
        &[
            "issue",
            "list",
            "--repo",
            repo,
            "--label",
            label,
            "--state",
            "open",
            "--limit",
            "200",
            "--json",
            "number,title,body",
        ],
    )
    .await?;
    let known: std::collections::HashSet<i64> = issues::list(core, project.id)?
        .into_iter()
        .filter_map(|i| i.github_number)
        .collect();
    let mut created = Vec::new();
    for gh in parse_issue_list(&json)? {
        if known.contains(&gh.number) {
            continue;
        }
        let input = IssueInput {
            project_id: project.id,
            title: gh.title,
            body: gh.body,
            labels: vec![label.clone()],
            ..Default::default()
        };
        let issue = issues::create(core, &input)?;
        core.db.with(|c| {
            c.execute(
                "UPDATE issues SET github_number = ?2 WHERE id = ?1",
                (issue.id, gh.number),
            )?;
            Ok(())
        })?;
        issues::queue(core, issue.id)?;
        created.push(issue.id);
    }
    Ok(created)
}

/// Runs `import_issues` for every project with a repo and label; errors are logged per project.
pub async fn sync_all(core: &Core) {
    let Ok(all) = projects::list(core) else {
        return;
    };
    for p in all {
        if let Err(e) = import_issues(core, &p).await {
            tracing::warn!("github import for project {}: {e:#}", p.id);
        }
    }
}

/// Posts an agent comment on the linked GitHub issue, if any. Best effort.
pub async fn mirror_comment(core: &Core, issue_id: i64, body: &str) {
    let Ok(issue) = issues::get(core, issue_id) else {
        return;
    };
    let Ok(project) = projects::get(core, issue.project_id) else {
        return;
    };
    let (Some(repo), Some(n)) = (&project.github_repo, issue.github_number) else {
        return;
    };
    let n = n.to_string();
    if let Err(e) = worker::cmd(
        Path::new(&project.path),
        "gh",
        &["issue", "comment", &n, "--repo", repo, "--body", body],
    )
    .await
    {
        tracing::warn!("mirroring comment to {repo}#{n}: {e:#}");
    }
}

/// Pushes the branch from `worktree` and opens a PR when `pr_url` is None. Returns the PR url.
pub async fn push_and_open_pr(
    project: &Project,
    issue: &issues::Issue,
    worktree: &Path,
    branch: &str,
    summary: &str,
) -> anyhow::Result<Option<String>> {
    let Some(repo) = &project.github_repo else {
        return Ok(None);
    };
    worker::cmd(worktree, "git", &["push", "-u", "origin", branch]).await?;
    if issue.pr_url.is_some() {
        return Ok(issue.pr_url.clone());
    }
    let mut body = summary.to_string();
    if let Some(n) = issue.github_number {
        body.push_str(&format!("\n\nCloses #{n}"));
    }
    let out = worker::cmd(
        worktree,
        "gh",
        &[
            "pr",
            "create",
            "--repo",
            repo,
            "--head",
            branch,
            "--base",
            &project.default_branch,
            "--title",
            &issue.title,
            "--body",
            &body,
        ],
    )
    .await?;
    Ok(out
        .lines()
        .rev()
        .find(|l| l.starts_with("http"))
        .map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gh_issue_list() {
        let json =
            r#"[{"number":7,"title":"Fix it","body":"details"},{"number":9,"title":"No body"}]"#;
        assert_eq!(
            parse_issue_list(json).unwrap(),
            vec![
                GhIssue {
                    number: 7,
                    title: "Fix it".into(),
                    body: "details".into()
                },
                GhIssue {
                    number: 9,
                    title: "No body".into(),
                    body: String::new()
                },
            ]
        );
    }
}
