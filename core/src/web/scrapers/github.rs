//! GitHub URLs (omp `web/scrapers/github.ts`): blobs via raw.githubusercontent.com, everything
//! else (repos, trees, commits, issues, PRs, Actions runs/jobs) via the REST API.

use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, client,
    format_media_duration, load_page, now_iso,
};

/// omp's `USER_AGENT` (`omp/<version>`).
pub(super) const USER_AGENT: &str = concat!("omp/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Blob,
    Tree,
    Repo,
    Commit,
    Issue,
    Issues,
    Pull,
    Pulls,
    Discussion,
    Discussions,
    ActionsRun,
    ActionsJob,
    Other,
}

struct GitHubUrl {
    kind: Kind,
    owner: String,
    repo: String,
    git_ref: Option<String>,
    path: Option<String>,
    number: Option<u64>,
    run_id: Option<u64>,
    job_id: Option<u64>,
}

fn digits(s: Option<&&str>) -> Option<u64> {
    let s = s?;
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

fn parse_github_url(url: &str) -> Option<GitHubUrl> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str() != Some("github.com") {
        return None;
    }
    let parts: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let mut gh = GitHubUrl {
        kind: Kind::Other,
        owner: parts[0].to_string(),
        repo: parts[1].to_string(),
        git_ref: None,
        path: None,
        number: None,
        run_id: None,
        job_id: None,
    };
    let rest = &parts[2..];
    let Some((section, sub)) = rest.split_first() else {
        gh.kind = Kind::Repo;
        return Some(gh);
    };
    match *section {
        "blob" | "tree" => {
            gh.kind = if *section == "blob" {
                Kind::Blob
            } else {
                Kind::Tree
            };
            gh.git_ref = sub.first().map(|s| s.to_string());
            gh.path = Some(sub.get(1..).unwrap_or(&[]).join("/"));
        }
        "commit" => {
            if let Some(r) = sub.first().filter(|s| !s.is_empty()) {
                gh.kind = Kind::Commit;
                gh.git_ref = Some(r.to_string());
            }
        }
        "issues" | "pull" | "discussions" => {
            let (one, many) = match *section {
                "issues" => (Kind::Issue, Kind::Issues),
                "pull" => (Kind::Pull, Kind::Pulls),
                _ => (Kind::Discussion, Kind::Discussions),
            };
            match digits(sub.first()) {
                Some(n) => {
                    gh.kind = one;
                    gh.number = Some(n);
                }
                None => gh.kind = many,
            }
        }
        "pulls" => gh.kind = Kind::Pulls,
        "actions" => {
            // /actions/runs/{runId}[/job(s)/{jobId}]
            if sub.first() == Some(&"runs")
                && let Some(run_id) = digits(sub.get(1))
            {
                gh.run_id = Some(run_id);
                let seg = sub.get(2).copied();
                match (seg, digits(sub.get(3))) {
                    (Some("job" | "jobs"), Some(job_id)) => {
                        gh.kind = Kind::ActionsJob;
                        gh.job_id = Some(job_id);
                    }
                    _ => gh.kind = Kind::ActionsRun,
                }
            }
        }
        _ => {}
    }
    Some(gh)
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// JS template rendering of a JSON scalar.
fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".into(),
        Some(other) => other.to_string(),
    }
}

fn login(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|u| u.get("login"))
        .and_then(Value::as_str)
        .unwrap_or("ghost")
        .to_string()
}

fn arr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn short(sha: &str, n: usize) -> &str {
    sha.get(..n).unwrap_or(sha)
}

/// `GITHUB_TOKEN` / `GH_TOKEN`, then the stored `github` credential.
async fn github_token(cx: &WebCx) -> Option<String> {
    router::env_var("GITHUB_TOKEN")
        .filter(|t| !t.is_empty())
        .or_else(|| router::env_var("GH_TOKEN").filter(|t| !t.is_empty()))
        .or(cx.env.credential("github").await)
}

/// GET `https://api.github.com{endpoint}`; `None` on any HTTP/transport/JSON failure.
pub(super) async fn fetch_github_api(
    endpoint: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<Value>, Aborted> {
    let token = github_token(cx).await;
    let mut req = client()
        .get(format!("https://api.github.com{endpoint}"))
        .header("Accept", "application/vnd.github.v3+json")
        .header("User-Agent", USER_AGENT);
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let work = async {
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<Value>().await.ok()
    };
    let deadline = Duration::from_secs_f64(timeout.max(0.001));
    Ok(
        crate::web::http::cancellable(&cx.cancel, tokio::time::timeout(deadline, work))
            .await?
            .ok()
            .flatten(),
    )
}

async fn fetch_issue_comments(
    gh: &GitHubUrl,
    number: &str,
    expected: u64,
    timeout: f64,
    cx: &WebCx,
) -> Result<Vec<Value>, Aborted> {
    const PER_PAGE: usize = 100;
    let mut comments = Vec::new();
    let mut page = 1;
    while (comments.len() as u64) < expected {
        let endpoint = format!(
            "/repos/{}/{}/issues/{number}/comments?per_page={PER_PAGE}&page={page}",
            gh.owner, gh.repo
        );
        let Some(Value::Array(page_comments)) = fetch_github_api(&endpoint, timeout, cx).await?
        else {
            break;
        };
        if page_comments.is_empty() {
            break;
        }
        let n = page_comments.len();
        comments.extend(page_comments);
        if n < PER_PAGE {
            break;
        }
        page += 1;
    }
    Ok(comments)
}

async fn render_issue(gh: &GitHubUrl, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let n = gh.number.unwrap_or_default();
    let endpoint = if gh.kind == Kind::Pull {
        format!("/repos/{}/{}/pulls/{n}", gh.owner, gh.repo)
    } else {
        format!("/repos/{}/{}/issues/{n}", gh.owner, gh.repo)
    };
    let Some(issue) = fetch_github_api(&endpoint, timeout, cx).await? else {
        return Ok(None);
    };
    let merged = issue
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = if gh.kind == Kind::Pull && merged {
        "merged".to_string()
    } else {
        js(issue.get("state"))
    };
    let number = js(issue.get("number"));
    let mut md = format!("# {}\n\n", js(issue.get("title")));
    md += &format!(
        "**#{number}** · {state} · opened by @{}\n",
        login(&issue, "user")
    );
    md += &format!(
        "Created: {} · Updated: {}\n",
        js(issue.get("created_at")),
        js(issue.get("updated_at"))
    );
    let labels = arr(&issue, "labels");
    if !labels.is_empty() {
        let names: Vec<&str> = labels.iter().map(|l| s(l, "name")).collect();
        md += &format!("Labels: {}\n", names.join(", "));
    }
    md += "\n---\n\n";
    md += opt(&issue, "body").unwrap_or("*No description provided.*");
    md += "\n\n---\n\n";

    let total = issue.get("comments").and_then(Value::as_u64).unwrap_or(0);
    if total > 0 {
        let comments = fetch_issue_comments(gh, &number, total, timeout, cx).await?;
        if !comments.is_empty() {
            let count = if total > comments.len() as u64 {
                format!("{} of {total}", comments.len())
            } else {
                comments.len().to_string()
            };
            md += &format!("## Comments ({count})\n\n");
            for c in &comments {
                md += &format!(
                    "### @{} · {}\n\n",
                    login(c, "user"),
                    js(c.get("created_at"))
                );
                md += &format!("{}\n\n---\n\n", js(c.get("body")));
            }
        }
    }
    Ok(Some(md))
}

/// Commit metadata, message and per-file diff; the commits API inlines `files[].patch`.
async fn render_commit(
    gh: &GitHubUrl,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let endpoint = format!(
        "/repos/{}/{}/commits/{}",
        gh.owner,
        gh.repo,
        gh.git_ref.as_deref().unwrap_or("")
    );
    let Some(commit) = fetch_github_api(&endpoint, timeout, cx).await? else {
        return Ok(None);
    };
    let inner = commit.get("commit").cloned().unwrap_or(Value::Null);
    let message = s(&inner, "message");
    let mut lines = message.split('\n');
    let subject = lines.next().unwrap_or("");
    let body = lines.collect::<Vec<_>>().join("\n");
    let sha = s(&commit, "sha");
    let author_name = match commit
        .get("author")
        .and_then(|a| a.get("login"))
        .and_then(Value::as_str)
    {
        Some(l) if !l.is_empty() => format!("@{l}"),
        _ => inner
            .get("author")
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
    };
    let authored_at = inner
        .get("author")
        .and_then(|a| a.get("date"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let title = if subject.is_empty() {
        short(sha, 7)
    } else {
        subject
    };
    let mut md = format!("# {title}\n\n");
    md += &format!("**{}** · authored by {author_name}", short(sha, 12));
    if !authored_at.is_empty() {
        md += &format!(" · {authored_at}");
    }
    md += "\n";
    let files = arr(&commit, "files");
    if let Some(stats) = commit.get("stats").filter(|v| v.is_object()) {
        let add = stats.get("additions").and_then(Value::as_u64).unwrap_or(0);
        let del = stats.get("deletions").and_then(Value::as_u64).unwrap_or(0);
        let n = files.len();
        md += &format!(
            "{n} file{} changed · +{add} −{del}\n",
            if n == 1 { "" } else { "s" }
        );
    }
    let parents = arr(&commit, "parents");
    if !parents.is_empty() {
        let shas: Vec<&str> = parents.iter().map(|p| short(s(p, "sha"), 12)).collect();
        md += &format!("Parents: {}\n", shas.join(", "));
    }
    let body = body.trim();
    if !body.is_empty() {
        md += &format!("\n{body}\n");
    }
    if !files.is_empty() {
        md += &format!("\n---\n\n## Files ({})\n\n", files.len());
        for f in files {
            let name = match opt(f, "previous_filename") {
                Some(prev) => format!("{prev} → {}", s(f, "filename")),
                None => s(f, "filename").to_string(),
            };
            md += &format!("### {name}\n\n");
            md += &format!(
                "{} · +{} −{}\n\n",
                js(f.get("status")),
                js(f.get("additions")),
                js(f.get("deletions"))
            );
            match opt(f, "patch") {
                Some(patch) => md += &format!("```diff\n{patch}\n```\n\n"),
                None => md += "*No textual diff (binary or too large).*\n\n",
            }
        }
    }
    Ok(Some(md))
}

async fn render_issues_list(
    gh: &GitHubUrl,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let endpoint = format!(
        "/repos/{}/{}/issues?state=open&per_page=30",
        gh.owner, gh.repo
    );
    let Some(Value::Array(issues)) = fetch_github_api(&endpoint, timeout, cx).await? else {
        return Ok(None);
    };
    let mut md = format!("# {}/{} - Open Issues\n\n", gh.owner, gh.repo);
    for issue in &issues {
        if issue.get("pull_request").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let labels = arr(issue, "labels");
        let labels = if labels.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = labels.iter().map(|l| s(l, "name")).collect();
            format!(" [{}]", names.join(", "))
        };
        md += &format!(
            "- **#{}** {}{labels}\n",
            js(issue.get("number")),
            js(issue.get("title"))
        );
        md += &format!(
            "  by @{} · {} comments · {}\n\n",
            login(issue, "user"),
            js(issue.get("comments")),
            js(issue.get("created_at"))
        );
    }
    Ok(Some(md))
}

async fn render_tree(gh: &GitHubUrl, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let Some(repo) =
        fetch_github_api(&format!("/repos/{}/{}", gh.owner, gh.repo), timeout, cx).await?
    else {
        return Ok(None);
    };
    let git_ref = gh
        .git_ref
        .as_deref()
        .filter(|r| !r.is_empty())
        .unwrap_or(s(&repo, "default_branch"))
        .to_string();
    let dir_path = gh.path.as_deref().unwrap_or("");
    let shown = if dir_path.is_empty() {
        "(root)"
    } else {
        dir_path
    };
    let mut md = format!("# {}/{shown}\n\n", js(repo.get("full_name")));
    md += &format!("**Branch:** {git_ref}\n\n");

    let endpoint = format!(
        "/repos/{}/{}/contents/{dir_path}?ref={git_ref}",
        gh.owner, gh.repo
    );
    if let Some(Value::Array(mut items)) = fetch_github_api(&endpoint, timeout, cx).await? {
        // Directories first, then alphabetical.
        items.sort_by(|a, b| {
            let (ad, bd) = (s(a, "type") == "dir", s(b, "type") == "dir");
            bd.cmp(&ad).then_with(|| {
                let (an, bn) = (s(a, "name"), s(b, "name"));
                an.to_lowercase()
                    .cmp(&bn.to_lowercase())
                    .then_with(|| an.cmp(bn))
            })
        });
        md += "## Contents\n\n```\n";
        for item in &items {
            let ty = s(item, "type");
            let prefix = if ty == "dir" { "[dir] " } else { "      " };
            let size = match item.get("size").and_then(Value::as_u64) {
                Some(n) if n > 0 && ty == "file" => format!(" ({n} bytes)"),
                _ => String::new(),
            };
            md += &format!("{prefix}{}{size}\n", s(item, "name"));
        }
        md += "```\n\n";

        let readme = items
            .iter()
            .find(|i| s(i, "type") == "file" && s(i, "name").eq_ignore_ascii_case("readme.md"));
        if let Some(readme) = readme {
            let name = s(readme, "name");
            let readme_path = if dir_path.is_empty() {
                name.to_string()
            } else {
                format!("{dir_path}/{name}")
            };
            let raw = format!(
                "https://raw.githubusercontent.com/{}/{}/{git_ref}/{readme_path}",
                gh.owner, gh.repo
            );
            let r = load_page(&raw, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
            if r.ok {
                md += &format!("---\n\n## README\n\n{}", r.content);
            }
        }
    }
    Ok(Some(md))
}

async fn render_repo(gh: &GitHubUrl, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    // `HEAD` resolves to the default branch, so all three requests run at once.
    let base = format!("/repos/{}/{}", gh.owner, gh.repo);
    let tree_ep = format!("{base}/git/trees/HEAD?recursive=1");
    let readme_ep = format!("{base}/readme");
    let (repo, tree, readme) = tokio::join!(
        fetch_github_api(&base, timeout, cx),
        fetch_github_api(&tree_ep, timeout, cx),
        fetch_github_api(&readme_ep, timeout, cx),
    );
    let Some(repo) = repo? else {
        return Ok(None);
    };
    let (tree, readme) = (tree?, readme?);

    let mut md = format!("# {}\n\n", js(repo.get("full_name")));
    if let Some(d) = opt(&repo, "description") {
        md += &format!("{d}\n\n");
    }
    md += &format!(
        "Stars: {} · Forks: {} · Issues: {}\n",
        js(repo.get("stargazers_count")),
        js(repo.get("forks_count")),
        js(repo.get("open_issues_count"))
    );
    if let Some(l) = opt(&repo, "language") {
        md += &format!("Language: {l}\n");
    }
    if let Some(lic) = repo.get("license").filter(|v| v.is_object()) {
        md += &format!("License: {}\n", js(lic.get("name")));
    }
    md += "\n---\n\n";

    if let Some(tree) = tree {
        let items = arr(&tree, "tree");
        md += "## Files\n\n```\n";
        for item in items.iter().take(100) {
            let prefix = if s(item, "type") == "tree" {
                "[dir] "
            } else {
                "      "
            };
            md += &format!("{prefix}{}\n", s(item, "path"));
        }
        if items.len() > 100 {
            md += &format!("[…{} files elided…]\n", items.len() - 100);
        }
        md += "```\n\n";
    }

    if let Some(readme) = readme
        && s(&readme, "encoding") == "base64"
    {
        let clean: String = s(&readme, "content")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(clean)
            .unwrap_or_default();
        md += &format!("## README\n\n{}", String::from_utf8_lossy(&bytes));
    }
    Ok(Some(md))
}

/// `completed (failure)`.
fn status_label(status: &str, conclusion: Option<&str>) -> String {
    match conclusion {
        Some(c) if !c.is_empty() => format!("{status} ({c})"),
        _ => status.to_string(),
    }
}

/// Duration between two ISO timestamps; empty when unknown.
fn action_duration(start: Option<&str>, end: Option<&str>) -> String {
    let (Some(start), Some(end)) = (
        start.filter(|s| !s.is_empty()),
        end.filter(|s| !s.is_empty()),
    ) else {
        return String::new();
    };
    let parse = |v: &str| chrono::DateTime::parse_from_rfc3339(v).ok();
    let (Some(a), Some(b)) = (parse(start), parse(end)) else {
        return String::new();
    };
    let ms = (b - a).num_milliseconds();
    if ms < 0 {
        return String::new();
    }
    format_media_duration((ms as f64 / 1000.0).round())
}

/// Escape `|` so names can't break a table row.
fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// Strip the per-line ISO timestamp GitHub prepends to job log lines, and the leading BOM.
pub fn strip_actions_log_timestamps(logs: &str) -> String {
    static TS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^\d{4}-\d{2}-\d{2}T[\d:.]+Z ").unwrap());
    TS.replace_all(logs.strip_prefix('\u{FEFF}').unwrap_or(logs), "")
        .into_owned()
}

fn render_steps(steps: &[Value]) -> String {
    if steps.is_empty() {
        return String::new();
    }
    let mut md = String::from("| # | Step | Status | Conclusion | Duration |\n");
    md += "|---|------|--------|------------|----------|\n";
    for step in steps {
        let dur = action_duration(opt(step, "started_at"), opt(step, "completed_at"));
        let dur = if dur.is_empty() { "-".to_string() } else { dur };
        md += &format!(
            "| {} | {} | {} | {} | {dur} |\n",
            js(step.get("number")),
            escape_cell(s(step, "name")),
            s(step, "status"),
            opt(step, "conclusion").unwrap_or("-")
        );
    }
    md + "\n"
}

fn render_run_meta(run: &Value) -> String {
    let mut md = format!(
        "**Workflow:** {}\n",
        opt(run, "name").unwrap_or("(unknown)")
    );
    md += &format!("**Run:** #{}", js(run.get("run_number")));
    if let Some(a) = run.get("run_attempt").and_then(Value::as_u64)
        && a > 1
    {
        md += &format!(" (attempt {a})");
    }
    md += &format!(
        " · {}\n",
        status_label(s(run, "status"), opt(run, "conclusion"))
    );
    if let Some(branch) = opt(run, "head_branch") {
        let sha = opt(run, "head_sha")
            .map(|s| format!(" @ {}", short(s, 7)))
            .unwrap_or_default();
        md += &format!("**Branch:** {branch}{sha}\n");
    }
    let actor = ["triggering_actor", "actor"].iter().find_map(|k| {
        run.get(*k)
            .and_then(|a| a.get("login"))
            .and_then(Value::as_str)
    });
    let by = actor.map(|a| format!(" · by @{a}")).unwrap_or_default();
    md += &format!("**Event:** {}{by}\n", js(run.get("event")));
    let started = run
        .get("run_started_at")
        .and_then(Value::as_str)
        .unwrap_or(s(run, "created_at"));
    let dur = action_duration(Some(started), opt(run, "updated_at"));
    let dur = if dur.is_empty() {
        String::new()
    } else {
        format!(" · Duration: {dur}")
    };
    md += &format!("Started: {started}{dur}\n");
    md += &format!("URL: {}\n", js(run.get("html_url")));
    md
}

/// A job's plain-text logs; `None` without a token, or when expired/private.
async fn fetch_job_logs(
    gh: &GitHubUrl,
    job_id: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<(String, bool)>, Aborted> {
    let mut opts = LoadPageOptions::timeout(timeout)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(t) = github_token(cx).await {
        opts = opts.header("Authorization", format!("Bearer {t}"));
    }
    // 302 → signed log URL on another origin; the client drops Authorization on that hop.
    let url = format!(
        "https://api.github.com/repos/{}/{}/actions/jobs/{job_id}/logs",
        gh.owner, gh.repo
    );
    let r = load_page(&url, &opts, &cx.cancel).await?;
    Ok((r.ok && !r.content.is_empty()).then_some((r.content, r.truncated)))
}

/// Run metadata plus jobs; steps only for jobs that did not succeed.
async fn render_actions_run(
    gh: &GitHubUrl,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let run_id = gh.run_id.unwrap_or_default();
    let base = format!("/repos/{}/{}/actions/runs/{run_id}", gh.owner, gh.repo);
    let jobs_ep = format!("{base}/jobs?per_page=100");
    let (run, jobs) = tokio::join!(
        fetch_github_api(&base, timeout, cx),
        fetch_github_api(&jobs_ep, timeout, cx)
    );
    let Some(run) = run? else {
        return Ok(None);
    };
    let jobs = jobs?;
    let title = opt(&run, "display_title")
        .or_else(|| opt(&run, "name"))
        .map(str::to_string)
        .unwrap_or_else(|| format!("Run #{}", js(run.get("run_number"))));
    let mut md = format!("# {title}\n\n");
    md += &render_run_meta(&run);
    md += "\n---\n\n";
    if let Some(jobs) = jobs {
        let jobs = arr(&jobs, "jobs");
        md += &format!("## Jobs ({})\n\n", jobs.len());
        for job in jobs {
            let dur = action_duration(opt(job, "started_at"), opt(job, "completed_at"));
            let dur = if dur.is_empty() {
                String::new()
            } else {
                format!(" ({dur})")
            };
            md += &format!(
                "### {} — {}{dur}\n\n",
                escape_cell(s(job, "name")),
                status_label(s(job, "status"), opt(job, "conclusion"))
            );
            if job.get("conclusion").and_then(Value::as_str) != Some("success") {
                md += &render_steps(arr(job, "steps"));
            }
        }
    }
    Ok(Some(md))
}

/// One job: run context, step table, full logs.
async fn render_actions_job(
    gh: &GitHubUrl,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<(String, bool)>, Aborted> {
    let run_ep = |id: &str| format!("/repos/{}/{}/actions/runs/{id}", gh.owner, gh.repo);
    let job_ep = format!(
        "/repos/{}/{}/actions/jobs/{}",
        gh.owner,
        gh.repo,
        gh.job_id.unwrap_or_default()
    );
    let url_run_ep = run_ep(&gh.run_id.unwrap_or_default().to_string());
    let (job, url_run) = tokio::join!(
        fetch_github_api(&job_ep, timeout, cx),
        fetch_github_api(&url_run_ep, timeout, cx)
    );
    let Some(job) = job? else {
        return Ok(None);
    };
    let url_run = url_run?;
    let job_run_id = job.get("run_id").and_then(Value::as_u64);
    let run = if job_run_id == gh.run_id {
        url_run
    } else {
        fetch_github_api(&run_ep(&js(job.get("run_id"))), timeout, cx).await?
    };

    let name = escape_cell(s(&job, "name"));
    let mut md = format!("# {name}\n\n");
    if let Some(run) = &run {
        md += &render_run_meta(run);
    } else if let Some(wf) = opt(&job, "workflow_name") {
        md += &format!("**Workflow:** {wf}\n");
        if let Some(b) = opt(&job, "head_branch") {
            md += &format!("**Branch:** {b}\n");
        }
    }
    let dur = action_duration(opt(&job, "started_at"), opt(&job, "completed_at"));
    let dur = if dur.is_empty() {
        String::new()
    } else {
        format!(" · {dur}")
    };
    md += &format!(
        "**Job:** {name} · {}{dur}\n",
        status_label(s(&job, "status"), opt(&job, "conclusion"))
    );
    if let Some(r) = opt(&job, "runner_name") {
        md += &format!("**Runner:** {r}\n");
    }
    if let Some(u) = opt(&job, "html_url") {
        md += &format!("URL: {u}\n");
    }
    md += "\n---\n\n";
    let steps = render_steps(arr(&job, "steps"));
    if !steps.is_empty() {
        md += &format!("## Steps\n\n{steps}");
    }
    let logs = fetch_job_logs(gh, &js(job.get("id")), timeout, cx).await?;
    md += "## Logs\n\n";
    let truncated = match logs {
        Some((content, truncated)) => {
            md += &strip_actions_log_timestamps(&content);
            truncated
        }
        None => {
            md += "*Logs unavailable — requires a GITHUB_TOKEN/GH_TOKEN with read access, or the run's logs have expired.*\n";
            false
        }
    };
    Ok(Some((md, truncated)))
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        let Some(gh) = parse_github_url(url) else {
            return Ok(None);
        };
        let fetched_at = now_iso();
        let api_note = || vec!["Fetched via GitHub API".to_string()];
        let api = |md: String, method: &str| {
            build_result(
                &md,
                ResultOpts {
                    url,
                    method,
                    fetched_at: &fetched_at,
                    notes: api_note(),
                    ..Default::default()
                },
            )
        };
        let out = match gh.kind {
            Kind::Blob => {
                let raw = format!(
                    "https://raw.githubusercontent.com/{}/{}/{}/{}",
                    gh.owner,
                    gh.repo,
                    gh.git_ref.as_deref().unwrap_or("undefined"),
                    gh.path.as_deref().unwrap_or("")
                );
                let r = load_page(&raw, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
                r.ok.then(|| {
                    build_result(
                        &r.content,
                        ResultOpts {
                            url,
                            final_url: Some(&raw),
                            method: "github-raw",
                            fetched_at: &fetched_at,
                            notes: vec![format!("Fetched raw: {raw}")],
                            content_type: Some("text/plain"),
                            truncated: r.truncated,
                        },
                    )
                })
            }
            Kind::Tree => render_tree(&gh, timeout, cx)
                .await?
                .map(|md| api(md, "github-tree")),
            Kind::Commit => render_commit(&gh, timeout, cx)
                .await?
                .map(|md| api(md, "github-commit")),
            Kind::Issue | Kind::Pull => {
                let method = if gh.kind == Kind::Pull {
                    "github-pr"
                } else {
                    "github-issue"
                };
                render_issue(&gh, timeout, cx)
                    .await?
                    .map(|md| api(md, method))
            }
            Kind::Issues => render_issues_list(&gh, timeout, cx)
                .await?
                .map(|md| api(md, "github-issues")),
            Kind::Repo => render_repo(&gh, timeout, cx)
                .await?
                .map(|md| api(md, "github-repo")),
            Kind::ActionsRun => render_actions_run(&gh, timeout, cx)
                .await?
                .map(|md| api(md, "github-actions-run")),
            Kind::ActionsJob => {
                render_actions_job(&gh, timeout, cx)
                    .await?
                    .map(|(md, truncated)| {
                        build_result(
                            &md,
                            ResultOpts {
                                url,
                                method: "github-actions-job",
                                fetched_at: &fetched_at,
                                notes: api_note(),
                                truncated,
                                ..Default::default()
                            },
                        )
                    })
            }
            Kind::Pulls | Kind::Discussion | Kind::Discussions | Kind::Other => None,
        };
        Ok(out)
    })
}
