//! Sourcegraph (omp `web/scrapers/sourcegraph.ts`): searches, repositories and files via the
//! sourcegraph.com GraphQL API.

use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, load_page, now_iso,
    try_parse_json,
};

const GRAPHQL_ENDPOINT: &str = "https://sourcegraph.com/.api/graphql";
const MAX_RESULTS: usize = 10;

const REPO_QUERY: &str = "query Repo($name: String!) {
	repository(name: $name) {
		name
		url
		description
		defaultBranch {
			name
		}
	}
}";

const REPO_FILE_QUERY: &str = "query RepoFile($name: String!, $path: String!, $rev: String!) {
	repository(name: $name) {
		name
		url
		description
		defaultBranch {
			name
		}
		commit(rev: $rev) {
			blob(path: $path) {
				content
			}
		}
	}
}";

const SEARCH_QUERY: &str = "query Search($query: String!) {
	search(query: $query, version: V2) {
		results {
			results {
				__typename
				... on FileMatch {
					repository {
						name
						url
					}
					file {
						path
						url
					}
					lineMatches {
						preview
						lineNumber
					}
				}
				... on Repository {
					name
					url
				}
			}
			matchCount
			limitHit
		}
	}
}";

enum Target {
    Search(String),
    /// omp ignores a repo page's `@rev`.
    Repo {
        repo_name: String,
    },
    File {
        repo_name: String,
        rev: Option<String>,
        file_path: String,
    },
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn parse_sourcegraph_url(url: &str) -> Option<Target> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    if host != "sourcegraph.com" && host != "www.sourcegraph.com" {
        return None;
    }
    if parsed.path().starts_with("/search") {
        let query = parsed
            .query_pairs()
            .find(|(k, _)| k == "q")
            .map(|(_, v)| v.trim().to_string())
            .filter(|q| !q.is_empty())?;
        return Some(Target::Search(query));
    }
    // decodeURIComponent throws on malformed escapes, dropping the URL.
    let parts: Vec<String> = parsed
        .path()
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| urlencoding::decode(p).map(|d| d.into_owned()).ok())
        .collect::<Option<_>>()?;
    if parts.len() < 3 {
        return None;
    }
    let hyphen = parts.iter().position(|p| p == "-");
    let mut repo_parts: Vec<String> = match hyphen {
        Some(i) => parts[..i].to_vec(),
        None => parts.clone(),
    };
    if repo_parts.len() < 3 {
        return None;
    }
    let last = repo_parts.pop()?;
    let (repo_tail, rev) = match last.find('@') {
        Some(at) if at > 0 => (
            last[..at].to_string(),
            Some(last[at + 1..].to_string()).filter(|r| !r.is_empty()),
        ),
        _ => (last, None),
    };
    repo_parts.push(repo_tail);
    let repo_name = repo_parts.join("/");
    if let Some(i) = hyphen
        && parts.get(i + 1).map(String::as_str) == Some("blob")
    {
        let file_path = parts.get(i + 2..).unwrap_or_default().join("/");
        if file_path.is_empty() {
            return None;
        }
        return Some(Target::File {
            repo_name,
            rev,
            file_path,
        });
    }
    Some(Target::Repo { repo_name })
}

async fn fetch_graphql(
    query: &str,
    variables: Value,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<Value>, Aborted> {
    let opts = LoadPageOptions {
        method: reqwest::Method::POST,
        body: Some(json!({ "query": query, "variables": variables }).to_string()),
        ..LoadPageOptions::timeout(timeout)
    }
    .header("Accept", "application/json")
    .header("Content-Type", "application/json");
    let result = load_page(GRAPHQL_ENDPOINT, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(mut parsed) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    let data = parsed["data"].take();
    if data.is_null() || data == Value::Bool(false) {
        return Ok(None);
    }
    if parsed["errors"].as_array().is_some_and(|e| !e.is_empty()) {
        return Ok(None);
    }
    Ok(Some(data))
}

fn non_empty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

fn format_repo_markdown(repo: &Value) -> String {
    let mut md = format!("# {}\n\n", repo["name"].as_str().unwrap_or("undefined"));
    if let Some(d) = non_empty(&repo["description"]) {
        md.push_str(&format!("{d}\n\n"));
    }
    md.push_str(&format!(
        "**URL:** {}\n",
        repo["url"].as_str().unwrap_or("undefined")
    ));
    if let Some(b) = non_empty(&repo["defaultBranch"]["name"]) {
        md.push_str(&format!("**Default branch:** {b}\n"));
    }
    md
}

async fn render_repo(repo_name: &str, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let data = fetch_graphql(REPO_QUERY, json!({ "name": repo_name }), timeout, cx).await?;
    Ok(data
        .as_ref()
        .map(|d| &d["repository"])
        .filter(|r| r.is_object())
        .map(format_repo_markdown))
}

async fn render_file(
    repo_name: &str,
    file_path: &str,
    rev: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    let data = fetch_graphql(
        REPO_FILE_QUERY,
        json!({ "name": repo_name, "path": file_path, "rev": rev }),
        timeout,
        cx,
    )
    .await?;
    let Some(repo) = data
        .as_ref()
        .map(|d| &d["repository"])
        .filter(|r| r.is_object())
    else {
        return Ok(None);
    };
    let Some(content) = repo["commit"]["blob"]["content"].as_str() else {
        return Ok(None);
    };
    let mut md = format!("{}\n", format_repo_markdown(repo));
    md.push_str(&format!("**Path:** {file_path}\n"));
    md.push_str(&format!("**Revision:** {rev}\n\n"));
    md.push_str("---\n\n## File\n\n");
    md.push_str("```text\n");
    md.push_str(&format!("{content}\n"));
    md.push_str("```\n");
    Ok(Some(md))
}

async fn render_search(query: &str, timeout: f64, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let data = fetch_graphql(SEARCH_QUERY, json!({ "query": query }), timeout, cx).await?;
    let Some(results_data) = data
        .as_ref()
        .map(|d| &d["search"]["results"])
        .filter(|r| r.is_object())
    else {
        return Ok(None);
    };
    let results: &[Value] = results_data["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut md = String::from("# Sourcegraph Search\n\n");
    md.push_str(&format!("**Query:** `{query}`\n"));
    if let Some(n) = results_data["matchCount"].as_number() {
        md.push_str(&format!("**Matches:** {n}\n"));
    }
    if let Some(hit) = results_data["limitHit"].as_bool() {
        md.push_str(&format!(
            "**Limit hit:** {}\n",
            if hit { "yes" } else { "no" }
        ));
    }
    md.push('\n');

    if results.is_empty() {
        md.push_str("_No results._\n");
        return Ok(Some(md));
    }

    md.push_str("## Results\n\n");
    for result in results.iter().take(MAX_RESULTS) {
        match result["__typename"].as_str() {
            Some("FileMatch") => {
                let repo_name = result["repository"]["name"].as_str().unwrap_or("unknown");
                let file_path = result["file"]["path"].as_str().unwrap_or("unknown");
                md.push_str(&format!("### {repo_name}/{file_path}\n\n"));
                if let Some(u) = non_empty(&result["repository"]["url"]) {
                    md.push_str(&format!("**Repository:** {u}\n"));
                }
                if let Some(u) = non_empty(&result["file"]["url"]) {
                    md.push_str(&format!("**File:** {u}\n"));
                }
                if let Some(lines) = result["lineMatches"].as_array()
                    && !lines.is_empty()
                {
                    md.push_str("\n```text\n");
                    for line in lines.iter().take(5) {
                        let preview = line["preview"].as_str().unwrap_or("").replace('\n', " ");
                        let number = line["lineNumber"]
                            .as_number()
                            .map_or_else(|| "0".to_string(), |n| n.to_string());
                        md.push_str(&format!("L{number}: {}\n", preview.trim()));
                    }
                    md.push_str("```\n\n");
                }
            }
            Some("Repository") => {
                let name = result["name"].as_str().unwrap_or("unknown");
                md.push_str(&format!("### {name}\n\n"));
                if let Some(u) = non_empty(&result["url"]) {
                    md.push_str(&format!("**Repository:** {u}\n"));
                }
                md.push('\n');
            }
            _ => {}
        }
    }
    if results.len() > MAX_RESULTS {
        md.push_str(&format!(
            "[…{} results elided…]\n",
            results.len() - MAX_RESULTS
        ));
    }
    Ok(Some(md))
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Some(target) = parse_sourcegraph_url(url) else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let (content, method) = match target {
        Target::Search(query) => (
            render_search(&query, timeout, cx).await?,
            "sourcegraph-search",
        ),
        Target::File {
            repo_name,
            rev,
            file_path,
        } => {
            let rev = rev.unwrap_or_else(|| "HEAD".into());
            (
                render_file(&repo_name, &file_path, &rev, timeout, cx).await?,
                "sourcegraph-file",
            )
        }
        Target::Repo { repo_name } => (
            render_repo(&repo_name, timeout, cx).await?,
            "sourcegraph-repo",
        ),
    };
    Ok(content.map(|md| {
        build_result(
            &md,
            ResultOpts {
                url,
                method,
                fetched_at: &fetched_at,
                notes: vec!["Fetched via Sourcegraph GraphQL API".into()],
                ..Default::default()
            },
        )
    }))
}
