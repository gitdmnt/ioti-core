//! gitlab.com repos, files, trees, issues and merge requests via the v4 API (omp `web/scrapers/gitlab.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, LoadPageResult, RenderResult, ResultOpts, build_result,
    format_iso_date, format_number, html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

#[derive(PartialEq, Eq)]
enum Kind {
    Repo,
    Blob,
    Tree,
    Issue,
    MergeRequest,
}

struct GitLabUrl {
    namespace: String,
    project: String,
    kind: Kind,
    git_ref: String,
    path: Option<String>,
    id: i64,
}

/// JS `parseInt` of a leading integer.
fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start();
    let end = t
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+'))))
        .map_or(t.len(), |(i, _)| i);
    t[..end].parse().ok()
}

fn parse_gitlab_url(url: &str) -> Option<GitLabUrl> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str() != Some("gitlab.com") {
        return None;
    }
    let seg: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if seg.len() < 2 {
        return None;
    }
    let mut gl = GitLabUrl {
        namespace: seg[0].to_string(),
        project: seg[1].to_string(),
        kind: Kind::Repo,
        git_ref: String::new(),
        path: None,
        id: 0,
    };
    let rest = &seg[2..];
    if rest.is_empty() {
        return Some(gl);
    }
    if rest[0] != "-" {
        return None;
    }
    let ty = rest.get(1).copied();
    let remaining = rest.get(2..).unwrap_or(&[]);
    match ty {
        Some("blob") if remaining.len() >= 2 => {
            gl.kind = Kind::Blob;
            gl.git_ref = remaining[0].to_string();
            gl.path = Some(remaining[1..].join("/"));
        }
        Some("tree") if !remaining.is_empty() => {
            gl.kind = Kind::Tree;
            gl.git_ref = remaining[0].to_string();
            gl.path = (remaining.len() > 1).then(|| remaining[1..].join("/"));
        }
        Some("issues") if remaining.len() == 1 => {
            gl.kind = Kind::Issue;
            gl.id = parse_int(remaining[0])?;
        }
        Some("merge_requests") if remaining.len() == 1 => {
            gl.kind = Kind::MergeRequest;
            gl.id = parse_int(remaining[0])?;
        }
        _ => return None,
    }
    Some(gl)
}

async fn get(url: &str, timeout: f64, cx: &WebCx) -> Result<LoadPageResult, Aborted> {
    load_page(url, &LoadPageOptions::timeout(timeout), &cx.cancel).await
}

fn project_api(gl: &GitLabUrl) -> String {
    let encoded = urlencoding::encode(&format!("{}/{}", gl.namespace, gl.project)).into_owned();
    format!("https://gitlab.com/api/v4/projects/{encoded}")
}

async fn get_project_id(gl: &GitLabUrl, timeout: f64, cx: &WebCx) -> Result<Option<i64>, Aborted> {
    let r = get(&project_api(gl), timeout, cx).await?;
    if !r.ok {
        return Ok(None);
    }
    Ok(try_parse_json::<Value>(&r.content)
        .and_then(|v| v.get("id").and_then(Value::as_i64))
        .filter(|&id| id != 0))
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn opt<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn num(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN)
}

fn js(v: &Value, key: &str) -> String {
    match v.get(key) {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn assignees(v: &Value) -> Vec<String> {
    v.get("assignees")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|x| s(x, "name").to_string()).collect())
        .unwrap_or_default()
}

async fn render_repo(gl: &GitLabUrl, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let r = get(&project_api(gl), timeout, cx).await?;
    if !r.ok {
        return Ok(None);
    }
    let Some(repo) = try_parse_json::<Value>(&r.content) else {
        return Ok(None);
    };
    let mut md = format!("# {}\n\n", js(&repo, "name"));
    if let Some(d) = opt(&repo, "description") {
        md += &format!("{d}\n\n");
    }
    md += &format!(
        "**Stars:** {} · **Forks:** {} · **Issues:** {}\n",
        format_number(num(&repo, "star_count")),
        format_number(num(&repo, "forks_count")),
        format_number(num(&repo, "open_issues_count"))
    );
    md += &format!(
        "**Visibility:** {} · **Default Branch:** {}\n",
        js(&repo, "visibility"),
        js(&repo, "default_branch")
    );
    let topics = strings(&repo, "topics");
    if !topics.is_empty() {
        md += &format!("**Topics:** {}\n", topics.join(", "));
    }
    md += &format!(
        "**Created:** {} · **Last Activity:** {}\n\n",
        format_iso_date(s(&repo, "created_at")),
        format_iso_date(s(&repo, "last_activity_at"))
    );
    if let Some(readme_url) = opt(&repo, "readme_url") {
        let rr = get(readme_url, timeout, cx).await?;
        if rr.ok && !rr.content.trim().is_empty() {
            md += &format!("---\n\n## README\n\n{}\n", rr.content);
        }
    }
    Ok(Some(md))
}

async fn render_tree(
    gl: &GitLabUrl,
    project_id: i64,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let path = gl.path.as_deref().unwrap_or("");
    let api = format!(
        "https://gitlab.com/api/v4/projects/{project_id}/repository/tree?ref={}&path={path}&per_page=100",
        gl.git_ref
    );
    let r = get(&api, timeout, cx).await?;
    if !r.ok {
        return Ok(None);
    }
    let Some(Value::Array(tree)) = try_parse_json::<Value>(&r.content) else {
        return Ok(None);
    };
    let shown = if path.is_empty() { "/" } else { path };
    let mut md = format!("# Directory: {shown}\n\n**Ref:** {}\n\n", gl.git_ref);
    let dirs: Vec<&Value> = tree.iter().filter(|i| s(i, "type") == "tree").collect();
    let files: Vec<&Value> = tree.iter().filter(|i| s(i, "type") == "blob").collect();
    if !dirs.is_empty() {
        md += &format!("## Directories ({})\n\n", dirs.len());
        for d in &dirs {
            md += &format!("- 📁 {}/\n", s(d, "name"));
        }
        md += "\n";
    }
    if !files.is_empty() {
        md += &format!("## Files ({})\n\n", files.len());
        for f in &files {
            md += &format!("- 📄 {}\n", s(f, "name"));
        }
    }
    Ok(Some(md))
}

fn author(v: &Value) -> (String, String) {
    let a = v.get("author").cloned().unwrap_or(Value::Null);
    (js(&a, "name"), js(&a, "username"))
}

fn description(v: &Value) -> String {
    match opt(v, "description") {
        Some(d) => html_to_basic_markdown(d),
        None => "*No description*".into(),
    }
}

async fn render_issue(
    gl: &GitLabUrl,
    project_id: i64,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let api = format!(
        "https://gitlab.com/api/v4/projects/{project_id}/issues/{}",
        gl.id
    );
    let r = get(&api, timeout, cx).await?;
    if !r.ok {
        return Ok(None);
    }
    let Some(issue) = try_parse_json::<Value>(&r.content) else {
        return Ok(None);
    };
    let (name, username) = author(&issue);
    let mut md = format!("# Issue #{}: {}\n\n", gl.id, js(&issue, "title"));
    md += &format!(
        "**State:** {} · **Author:** {name} (@{username})\n",
        s(&issue, "state").to_uppercase()
    );
    md += &format!(
        "**Created:** {} · **Updated:** {}\n",
        format_iso_date(s(&issue, "created_at")),
        format_iso_date(s(&issue, "updated_at"))
    );
    md += &format!(
        "**Upvotes:** {} · **Downvotes:** {} · **Comments:** {}\n",
        js(&issue, "upvotes"),
        js(&issue, "downvotes"),
        js(&issue, "user_notes_count")
    );
    let labels = strings(&issue, "labels");
    if !labels.is_empty() {
        md += &format!("**Labels:** {}\n", labels.join(", "));
    }
    let a = assignees(&issue);
    if !a.is_empty() {
        md += &format!("**Assignees:** {}\n", a.join(", "));
    }
    md += "\n---\n\n## Description\n\n";
    md += &description(&issue);
    Ok(Some(md))
}

async fn render_mr(
    gl: &GitLabUrl,
    project_id: i64,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let api = format!(
        "https://gitlab.com/api/v4/projects/{project_id}/merge_requests/{}",
        gl.id
    );
    let r = get(&api, timeout, cx).await?;
    if !r.ok {
        return Ok(None);
    }
    let Some(mr) = try_parse_json::<Value>(&r.content) else {
        return Ok(None);
    };
    let (name, username) = author(&mr);
    let mut md = format!("# MR !{}: {}\n\n", gl.id, js(&mr, "title"));
    if mr.get("draft").and_then(Value::as_bool).unwrap_or(false) {
        md += "**[DRAFT]** ";
    }
    md += &format!(
        "**State:** {} · **Author:** {name} (@{username})\n",
        s(&mr, "state").to_uppercase()
    );
    md += &format!(
        "**Branch:** {} → {}\n",
        js(&mr, "source_branch"),
        js(&mr, "target_branch")
    );
    md += &format!(
        "**Created:** {} · **Updated:** {}\n",
        format_iso_date(s(&mr, "created_at")),
        format_iso_date(s(&mr, "updated_at"))
    );
    md += &format!(
        "**Merge Status:** {} · **Upvotes:** {} · **Downvotes:** {} · **Comments:** {}\n",
        js(&mr, "merge_status"),
        js(&mr, "upvotes"),
        js(&mr, "downvotes"),
        js(&mr, "user_notes_count")
    );
    let labels = strings(&mr, "labels");
    if !labels.is_empty() {
        md += &format!("**Labels:** {}\n", labels.join(", "));
    }
    let a = assignees(&mr);
    if !a.is_empty() {
        md += &format!("**Assignees:** {}\n", a.join(", "));
    }
    md += "\n---\n\n## Description\n\n";
    md += &description(&mr);
    Ok(Some(md))
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        let Some(gl) = parse_gitlab_url(url) else {
            return Ok(None);
        };
        let fetched_at = now_iso();
        let result = |md: &str, method: &str, note: &str| {
            build_result(
                md,
                ResultOpts {
                    url,
                    method,
                    fetched_at: &fetched_at,
                    notes: vec![note.to_string()],
                    ..Default::default()
                },
            )
        };
        if gl.kind == Kind::Repo {
            return Ok(render_repo(&gl, timeout, cx)
                .await?
                .map(|md| result(&md, "gitlab-repo", "Fetched repository via GitLab API")));
        }
        let Some(project_id) = get_project_id(&gl, timeout, cx).await? else {
            return Ok(None);
        };
        Ok(match gl.kind {
            Kind::Blob => {
                let encoded = urlencoding::encode(gl.path.as_deref().unwrap_or(""));
                let api = format!(
                    "https://gitlab.com/api/v4/projects/{project_id}/repository/files/{encoded}/raw?ref={}",
                    gl.git_ref
                );
                let r = get(&api, timeout, cx).await?;
                r.ok.then(|| {
                    build_result(
                        &r.content,
                        ResultOpts {
                            url,
                            method: "gitlab-raw",
                            fetched_at: &fetched_at,
                            notes: vec!["Fetched raw file via GitLab API".into()],
                            content_type: Some("text/plain"),
                            truncated: r.truncated,
                            ..Default::default()
                        },
                    )
                })
            }
            Kind::Tree => render_tree(&gl, project_id, timeout, cx)
                .await?
                .map(|md| result(&md, "gitlab-tree", "Fetched directory tree via GitLab API")),
            Kind::Issue => render_issue(&gl, project_id, timeout, cx)
                .await?
                .map(|md| result(&md, "gitlab-issue", "Fetched issue via GitLab API")),
            Kind::MergeRequest => render_mr(&gl, project_id, timeout, cx)
                .await?
                .map(|md| result(&md, "gitlab-mr", "Fetched merge request via GitLab API")),
            Kind::Repo => None,
        })
    })
}
