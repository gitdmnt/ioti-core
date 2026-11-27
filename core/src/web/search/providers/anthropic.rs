//! Anthropic web search (omp `web/search/providers/anthropic.ts`): Claude's built-in
//! `web_search_20250305` tool, returning a synthesized answer with citations and source metadata.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::{Model, auth::ResolvedAuth};
use serde_json::{Map, Value, json};

use crate::web::WebCx;
use crate::web::http::{cancellable, client};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::providers::utils::classify_provider_http_error;
use crate::web::search::query::{QuerySyntax, StructuredQuery, format_query};
use crate::web::search::types::{
    SearchCitation, SearchError, SearchProviderError, SearchResponse, SearchSource, SearchUsage,
};

const DEFAULT_MAX_TOKENS: u32 = 4096;
const WEB_SEARCH_TOOL_NAME: &str = "web_search";
const WEB_SEARCH_TOOL_TYPE: &str = "web_search_20250305";
const VERTEX_ANTHROPIC_VERSION: &str = "vertex-2023-10-16";

/// Claude's search backend understands common Google-style operators. `site:` is intentionally
/// absent: site includes/excludes map onto the tool's `allowed_domains`/`blocked_domains`.
const ANTHROPIC_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: true,
    site: false,
    in_url: true,
    in_title: true,
    in_text: false,
    filetype: true,
    date_range: true,
};

struct QueryPlan {
    query: String,
    allowed_domains: Option<Vec<String>>,
    blocked_domains: Option<Vec<String>>,
}

/// `site:` includes become `allowed_domains`; `-site:` exclusions become `blocked_domains` only
/// without includes (mutually exclusive on the API). Directive-free queries pass through unchanged.
fn plan_query(raw: &str, parsed: &StructuredQuery) -> QueryPlan {
    if !parsed.has_directives {
        return QueryPlan {
            query: raw.to_string(),
            allowed_domains: None,
            blocked_domains: None,
        };
    }
    let hosts = |sites: &[String]| {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for site in sites {
            let host = site.split('/').next().unwrap_or("");
            if !host.is_empty() && seen.insert(host.to_string()) {
                out.push(host.to_string());
            }
        }
        out
    };
    let allowed = hosts(&parsed.sites);
    let blocked = if allowed.is_empty() {
        hosts(&parsed.excluded_sites)
    } else {
        Vec::new()
    };
    QueryPlan {
        query: format_query(parsed, &ANTHROPIC_QUERY_SYNTAX),
        allowed_domains: (!allowed.is_empty()).then_some(allowed),
        blocked_domains: (!blocked.is_empty()).then_some(blocked),
    }
}

/// System blocks: on Claude OAuth the router's Claude Code prefix plus a search instruction lead.
fn system_blocks(auth: &ResolvedAuth, system_prompt: &str) -> Vec<Value> {
    let mut texts: Vec<&str> = Vec::new();
    let is_oauth = auth.system_prefix.is_some();
    if let Some(prefix) = &auth.system_prefix {
        texts.push(prefix);
    }
    if is_oauth {
        texts.push("You are a helpful AI assistant with web search capabilities.");
    }
    let prompt = system_prompt.trim();
    if !prompt.is_empty() {
        texts.push(system_prompt);
    }
    texts
        .into_iter()
        .map(|t| json!({"type": "text", "text": t}))
        .collect()
}

async fn call_search(
    model: &Model,
    auth: &ResolvedAuth,
    plan: &QueryPlan,
    params: &SearchParams<'_>,
) -> Result<Value, SearchError> {
    let compat = params.cx.env.catalog.compat(model);
    let endpoint = router::wire_endpoint(model, &compat, auth).map_err(SearchError::Other)?;

    let mut tool = json!({"type": WEB_SEARCH_TOOL_TYPE, "name": WEB_SEARCH_TOOL_NAME});
    if let Some(d) = &plan.allowed_domains {
        tool["allowed_domains"] = json!(d);
    }
    if let Some(d) = &plan.blocked_domains {
        tool["blocked_domains"] = json!(d);
    }
    let mut body = Map::new();
    if !endpoint.vertex_anthropic {
        body.insert(
            "model".into(),
            json!(compat.request_model_id.as_deref().unwrap_or(&model.id)),
        );
    }
    body.insert(
        "max_tokens".into(),
        json!(params.max_output_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
    );
    body.insert(
        "messages".into(),
        json!([{"role": "user", "content": plan.query}]),
    );
    body.insert("tools".into(), json!([tool]));
    if let (Some(t), false) = (params.temperature, compat.no_sampling) {
        body.insert("temperature".into(), json!(t));
    }
    let system = system_blocks(auth, params.system_prompt);
    if !system.is_empty() {
        body.insert("system".into(), Value::Array(system));
    }
    if endpoint.vertex_anthropic {
        body.insert("anthropic_version".into(), json!(VERTEX_ANTHROPIC_VERSION));
    }

    let mut req = client().post(&endpoint.url);
    for (k, v) in &endpoint.headers {
        req = req.header(k, v);
    }
    let req = req.body(Value::Object(body).to_string());
    let fut = async {
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let code = status.as_u16();
            if let Some(e) = classify_provider_http_error("anthropic", code, &text) {
                return Err(e.into());
            }
            return Err(SearchProviderError::new(
                "anthropic",
                format!("Anthropic API error ({code}): {text}"),
                Some(code),
            )
            .into());
        }
        Ok::<Value, SearchError>(resp.json::<Value>().await?)
    };
    cancellable(&params.cx.cancel, tokio::time::timeout(params.timeout, fut))
        .await?
        .map_err(|_| SearchError::Other("The operation timed out.".into()))?
}

static PAGE_AGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(\d+)\s*(s|sec|second|m|min|minute|h|hour|d|day|w|week|mo|month|y|year)s?\s*(ago)?$",
    )
    .unwrap()
});

/// Human page age ("2 days ago", "3h ago") → seconds.
fn parse_page_age(page_age: Option<&str>) -> Option<i64> {
    let caps = PAGE_AGE.captures(page_age.filter(|s| !s.is_empty())?)?;
    let value: i64 = caps[1].parse().ok()?;
    let mult = match caps[2].to_ascii_lowercase().as_str() {
        "s" | "sec" | "second" => 1,
        "m" | "min" | "minute" => 60,
        "h" | "hour" => 3600,
        "d" | "day" => 86400,
        "w" | "week" => 604_800,
        "mo" | "month" => 2_592_000,
        "y" | "year" => 31_536_000,
        _ => 86400,
    };
    Some(value * mult)
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn parse_response(response: &Value, tool_prefix: Option<&str>) -> SearchResponse {
    // Citations split continuous text into adjacent text blocks; insert a paragraph break only
    // when non-empty text resumes after a non-text block.
    let mut answer = String::new();
    let mut previous_was_text = false;
    let mut search_queries = Vec::new();
    let mut sources = Vec::new();
    let mut citations = Vec::new();

    let empty = Vec::new();
    for block in response
        .get("content")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
        if ty != "text" {
            previous_was_text = false;
        }
        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let stripped = tool_prefix
            .and_then(|p| name.strip_prefix(p))
            .unwrap_or(name);
        if ty == "server_tool_use" && !name.is_empty() && stripped == WEB_SEARCH_TOOL_NAME {
            if let Some(q) = block
                .pointer("/input/query")
                .and_then(Value::as_str)
                .filter(|q| !q.is_empty())
            {
                search_queries.push(q.to_string());
            }
        } else if ty == "web_search_tool_result"
            && let Some(results) = block.get("content").and_then(Value::as_array)
        {
            for r in results {
                if r.get("type").and_then(Value::as_str) == Some("web_search_result") {
                    let page_age = r.get("page_age").and_then(Value::as_str);
                    sources.push(SearchSource {
                        title: str_of(r, "title").unwrap_or_default(),
                        url: str_of(r, "url").unwrap_or_default(),
                        snippet: None,
                        published_date: page_age.map(str::to_string),
                        age_seconds: parse_page_age(page_age),
                        author: None,
                    });
                }
            }
        } else if ty == "text"
            && let Some(text) = block
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
        {
            if !answer.is_empty() && !previous_was_text {
                answer.push_str("\n\n");
            }
            answer.push_str(text);
            previous_was_text = true;
            if let Some(cs) = block.get("citations").and_then(Value::as_array) {
                for c in cs {
                    citations.push(SearchCitation {
                        url: str_of(c, "url").unwrap_or_default(),
                        title: str_of(c, "title").unwrap_or_default(),
                        cited_text: str_of(c, "cited_text"),
                    });
                }
            }
        }
    }

    let usage = response.get("usage");
    let num = |p: &str| usage.and_then(|u| u.pointer(p)).and_then(Value::as_u64);
    SearchResponse {
        provider: "anthropic".into(),
        answer: (!answer.is_empty()).then_some(answer),
        sources,
        citations,
        search_queries,
        usage: Some(SearchUsage {
            input_tokens: num("/input_tokens"),
            output_tokens: num("/output_tokens"),
            search_requests: num("/server_tool_use/web_search_requests"),
            total_tokens: None,
        }),
        model: str_of(response, "model"),
        request_id: str_of(response, "id"),
        ..Default::default()
    }
}

fn search_api_key(model: &Model) -> Option<String> {
    (model.provider == "anthropic")
        .then(|| router::env_var("ANTHROPIC_SEARCH_API_KEY"))
        .flatten()
        .filter(|k| !k.is_empty())
}

async fn search_anthropic(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let model = params
        .model
        .ok_or_else(|| SearchError::Other("Anthropic web search requires a model".into()))?;
    let plan = plan_query(params.query, params.parsed);
    let missing = || {
        SearchError::from(SearchProviderError::new(
            "anthropic",
            format!(
                "Anthropic credentials not found for selected provider \"{}\".",
                model.provider
            ),
            None,
        ))
    };

    // ANTHROPIC_SEARCH_API_KEY is tried first; an auth rejection falls back to the provider's credentials.
    let response = if let Some(key) = search_api_key(model) {
        let auth = ResolvedAuth {
            api_key: Some(key),
            ..Default::default()
        };
        match call_search(model, &auth, &plan, params).await {
            Err(SearchError::Provider(e)) if matches!(e.status, Some(401 | 403)) => {
                match params.cx.env.auth.resolve(model).await {
                    Ok(auth) => (call_search(model, &auth, &plan, params).await?, auth),
                    Err(_) => return Err(e.into()),
                }
            }
            r => (r?, auth),
        }
    } else {
        let auth = params
            .cx
            .env
            .auth
            .resolve(model)
            .await
            .map_err(|_| missing())?;
        (call_search(model, &auth, &plan, params).await?, auth)
    };

    let (response, auth) = response;
    let mut result = parse_response(&response, auth.tool_prefix.as_deref());
    if let Some(n) = params
        .num_search_results
        .or(params.limit)
        .filter(|n| *n > 0)
    {
        result.sources.truncate(n as usize);
    }
    Ok(result)
}

pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn label(&self) -> &'static str {
        "Anthropic"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        let has_search_key =
            router::env_var("ANTHROPIC_SEARCH_API_KEY").is_some_and(|k| !k.is_empty());
        let available = match model {
            Some(m) => {
                cx.env.auth.has_credentials(m) || (m.provider == "anthropic" && has_search_key)
            }
            None => {
                has_search_key
                    || cx
                        .env
                        .auth
                        .status()
                        .iter()
                        .any(|s| s.provider == "anthropic")
            }
        };
        async move { available }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_anthropic(params).boxed()
    }
}
