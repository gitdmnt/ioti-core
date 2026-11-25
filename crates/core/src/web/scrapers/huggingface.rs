//! Hugging Face models, datasets, spaces and users via the Hub API (omp `scrapers/huggingface.ts`).

use futures::future::BoxFuture;
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, LoadPageResult, RenderResult, ResultOpts, build_result,
    format_number, load_page, now_iso, try_parse_json,
};

const RESERVED_PATHS: [&str; 7] = [
    "docs",
    "blog",
    "pricing",
    "enterprise",
    "join",
    "login",
    "settings",
];

enum Kind {
    Model,
    Dataset,
    Space,
    ModelOrUser,
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

/// Repo-root URLs only; sub-paths (`/raw/…`, `/blob/…`, `/tree/…`, `/discussions`) fall through
/// to the generic fetcher so it retrieves the actual file/page.
fn parse_huggingface_url(url: &str) -> Option<(Kind, String)> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str() != Some("huggingface.co") {
        return None;
    }
    let parts: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let first = *parts.first()?;
    if first == "datasets" {
        if parts.len() != 2 && parts.len() != 3 {
            return None;
        }
        return Some((Kind::Dataset, parts[1..].join("/")));
    }
    if first == "spaces" {
        if parts.len() != 3 {
            return None;
        }
        return Some((Kind::Space, format!("{}/{}", parts[1], parts[2])));
    }
    if RESERVED_PATHS.contains(&first) {
        return None;
    }
    match parts.len() {
        2 => Some((Kind::Model, format!("{}/{}", parts[0], parts[1]))),
        1 => Some((Kind::ModelOrUser, first.to_string())),
        _ => None,
    }
}

fn js(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => true,
    }
}

fn non_empty<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn join_list(v: Option<&Value>) -> Option<String> {
    let a = v?.as_array().filter(|a| !a.is_empty())?;
    Some(a.iter().map(|x| js(Some(x))).collect::<Vec<_>>().join(", "))
}

/// `**Label:** formatNumber(v)` when the key is present.
fn count_line(md: &mut String, v: &Value, key: &str, label: &str) {
    if let Some(n) = v.get(key) {
        *md += &format!(
            "**{label}:** {}\n",
            format_number(n.as_f64().unwrap_or(0.0))
        );
    }
}

fn language_line(md: &mut String, card: &Value) {
    let lang = card.get("language");
    if truthy(lang) {
        let langs = match lang {
            Some(Value::Array(a)) => a.iter().map(|x| js(Some(x))).collect::<Vec<_>>().join(", "),
            other => js(other),
        };
        *md += &format!("**Language:** {langs}\n");
    }
}

fn append_readme(md: &mut String, readme: &LoadPageResult, heading: &str) {
    if readme.ok && !readme.content.trim().is_empty() {
        *md += &format!("## {heading}\n\n{}", readme.content);
    }
}

fn result(url: &str, md: &str, final_url: &str, fetched_at: &str) -> Option<RenderResult> {
    Some(build_result(
        md,
        ResultOpts {
            url,
            final_url: Some(final_url),
            method: "huggingface",
            fetched_at,
            ..Default::default()
        },
    ))
}

async fn api_and_readme(
    api_url: &str,
    readme_url: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<(LoadPageResult, LoadPageResult), Aborted> {
    let (api_opts, readme_opts) = (
        LoadPageOptions::timeout(timeout),
        LoadPageOptions::timeout(timeout.min(5.0)),
    );
    let (api, readme) = tokio::join!(
        load_page(api_url, &api_opts, &cx.cancel),
        load_page(readme_url, &readme_opts, &cx.cancel)
    );
    Ok((api?, readme?))
}

fn parse(content: &str) -> Option<Value> {
    try_parse_json::<Value>(content).filter(|v| !v.is_null())
}

async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Some((kind, id)) = parse_huggingface_url(url) else {
        return Ok(None);
    };
    let fetched_at = now_iso();

    match kind {
        Kind::Model => {
            let (api, readme) = api_and_readme(
                &format!("https://huggingface.co/api/models/{id}"),
                &format!("https://huggingface.co/{id}/raw/main/README.md"),
                timeout,
                cx,
            )
            .await?;
            if !api.ok {
                return Ok(None);
            }
            let Some(model) = parse(&api.content) else {
                return Ok(None);
            };
            let mut md = format!("# {}\n\n", js(model.get("modelId")));
            if let Some(t) = non_empty(&model, "pipeline_tag") {
                md += &format!("**Task:** {t}\n");
            }
            if let Some(l) = non_empty(&model, "library_name") {
                md += &format!("**Library:** {l}\n");
            }
            count_line(&mut md, &model, "downloads", "Downloads");
            count_line(&mut md, &model, "likes", "Likes");
            if truthy(model.get("private")) {
                md += "**Visibility:** Private\n";
            }
            if truthy(model.get("gated")) {
                md += "**Access:** Gated\n";
            }
            if let Some(card) = model.get("cardData").filter(|c| truthy(Some(c))) {
                if let Some(l) = non_empty(card, "license") {
                    md += &format!("**License:** {l}\n");
                }
                language_line(&mut md, card);
                if let Some(d) = join_list(card.get("datasets")) {
                    md += &format!("**Datasets:** {d}\n");
                }
                if let Some(m) = join_list(card.get("metrics")) {
                    md += &format!("**Metrics:** {m}\n");
                }
            }
            if let Some(t) = join_list(model.get("tags")) {
                md += &format!("**Tags:** {t}\n");
            }
            md += "\n";
            append_readme(&mut md, &readme, "Model Card");
            Ok(result(url, &md, &api.final_url, &fetched_at))
        }
        Kind::Dataset => {
            let (api, readme) = api_and_readme(
                &format!("https://huggingface.co/api/datasets/{id}"),
                &format!("https://huggingface.co/datasets/{id}/raw/main/README.md"),
                timeout,
                cx,
            )
            .await?;
            if !api.ok {
                return Ok(None);
            }
            let Some(dataset) = parse(&api.content) else {
                return Ok(None);
            };
            let mut md = format!("# {}\n\n", js(dataset.get("id")));
            if let Some(d) = non_empty(&dataset, "description") {
                md += &format!("{d}\n\n");
            }
            count_line(&mut md, &dataset, "downloads", "Downloads");
            count_line(&mut md, &dataset, "likes", "Likes");
            if truthy(dataset.get("private")) {
                md += "**Visibility:** Private\n";
            }
            if truthy(dataset.get("gated")) {
                md += "**Access:** Gated\n";
            }
            if let Some(card) = dataset.get("cardData").filter(|c| truthy(Some(c))) {
                if let Some(l) = non_empty(card, "license") {
                    md += &format!("**License:** {l}\n");
                }
                language_line(&mut md, card);
                if let Some(t) = join_list(card.get("task_categories")) {
                    md += &format!("**Tasks:** {t}\n");
                }
                if let Some(s) = join_list(card.get("size_categories")) {
                    md += &format!("**Size:** {s}\n");
                }
            }
            if let Some(t) = join_list(dataset.get("tags")) {
                md += &format!("**Tags:** {t}\n");
            }
            md += "\n";
            append_readme(&mut md, &readme, "Dataset Card");
            Ok(result(url, &md, &api.final_url, &fetched_at))
        }
        Kind::Space => {
            let (api, readme) = api_and_readme(
                &format!("https://huggingface.co/api/spaces/{id}"),
                &format!("https://huggingface.co/spaces/{id}/raw/main/README.md"),
                timeout,
                cx,
            )
            .await?;
            if !api.ok {
                return Ok(None);
            }
            let Some(space) = parse(&api.content) else {
                return Ok(None);
            };
            let mut md = format!("# {}\n\n", js(space.get("id")));
            if let Some(t) = non_empty(&space, "title") {
                md += &format!("{t}\n\n");
            }
            if let Some(a) = non_empty(&space, "author") {
                md += &format!("**Author:** {a}\n");
            }
            if let Some(s) = non_empty(&space, "sdk") {
                md += &format!("**SDK:** {s}\n");
            }
            count_line(&mut md, &space, "likes", "Likes");
            if truthy(space.get("private")) {
                md += "**Visibility:** Private\n";
            }
            if let Some(card) = space.get("cardData").filter(|c| truthy(Some(c))) {
                if let Some(l) = non_empty(card, "license") {
                    md += &format!("**License:** {l}\n");
                }
                if let Some(a) = non_empty(card, "app_file") {
                    md += &format!("**App File:** {a}\n");
                }
            }
            if let Some(t) = join_list(space.get("tags")) {
                md += &format!("**Tags:** {t}\n");
            }
            md += "\n";
            append_readme(&mut md, &readme, "Space Info");
            Ok(result(url, &md, &api.final_url, &fetched_at))
        }
        Kind::ModelOrUser => {
            let model_result = load_page(
                &format!("https://huggingface.co/api/models/{id}"),
                &LoadPageOptions::timeout(timeout),
                &cx.cancel,
            )
            .await?;
            if model_result.ok
                && let Some(model) = parse(&model_result.content)
            {
                let readme = load_page(
                    &format!("https://huggingface.co/{id}/raw/main/README.md"),
                    &LoadPageOptions::timeout(timeout.min(5.0)),
                    &cx.cancel,
                )
                .await?;
                let mut md = format!("# {}\n\n", js(model.get("modelId")));
                if let Some(t) = non_empty(&model, "pipeline_tag") {
                    md += &format!("**Task:** {t}\n");
                }
                if let Some(l) = non_empty(&model, "library_name") {
                    md += &format!("**Library:** {l}\n");
                }
                count_line(&mut md, &model, "downloads", "Downloads");
                count_line(&mut md, &model, "likes", "Likes");
                if let Some(t) = join_list(model.get("tags")) {
                    md += &format!("**Tags:** {t}\n");
                }
                md += "\n";
                append_readme(&mut md, &readme, "Model Card");
                return Ok(result(url, &md, &model_result.final_url, &fetched_at));
            }

            let user_result = load_page(
                &format!("https://huggingface.co/api/users/{id}"),
                &LoadPageOptions::timeout(timeout),
                &cx.cancel,
            )
            .await?;
            if !user_result.ok {
                return Ok(None);
            }
            let Some(user) = parse(&user_result.content) else {
                return Ok(None);
            };
            let mut md = format!("# {}\n\n", non_empty(&user, "user").unwrap_or(&id));
            if let Some(f) = non_empty(&user, "fullname") {
                md += &format!("**Name:** {f}\n");
            }
            count_line(&mut md, &user, "numModels", "Models");
            count_line(&mut md, &user, "numDatasets", "Datasets");
            count_line(&mut md, &user, "numSpaces", "Spaces");
            if let Some(orgs) = user
                .get("orgs")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let names: Vec<String> = orgs.iter().map(|o| js(o.get("name"))).collect();
                md += &format!("**Organizations:** {}\n", names.join(", "));
            }
            Ok(result(url, &md, &user_result.final_url, &fetched_at))
        }
    }
}
