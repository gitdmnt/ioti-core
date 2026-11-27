//! Hacker News search (omp `providers/hackernews.ts`) over the public, keyless HN Search API
//! (Algolia), which indexes every story and comment. The pipeline routes queries scoped to
//! `site:news.ycombinator.com` here first.

use std::sync::LazyLock;

use futures::FutureExt;
use futures::future::BoxFuture;
use regex::Regex;
use router::Model;
use serde::Deserialize;

use super::utils::{classify_provider_http_error, normalize_search_text, read_limited_text};
use crate::web::WebCx;
use crate::web::http::{cancellable, client, decode_html_entities};
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{
    QuerySyntax, QueryTerm, StructuredQuery, format_query, parse_date_ms,
};
use crate::web::search::types::{
    Recency, SearchError, SearchProviderError, SearchResponse, SearchSource,
};
use crate::web::search::utils::{clamp_num_results, date_to_age_seconds, recency_after_date};

/// Relevance-ranked endpoint; ties break on points, then comment count.
const HN_SEARCH_URL: &str = "https://hn.algolia.com/api/v1/search";
const HN_ITEM_URL: &str = "https://news.ycombinator.com/item?id=";
const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 30;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Story,
    Comment,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Self::Story => "story",
            Self::Comment => "comment",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct Hit {
    #[serde(rename = "objectID")]
    object_id: Option<String>,
    author: Option<String>,
    created_at: Option<String>,
    title: Option<String>,
    url: Option<String>,
    story_text: Option<String>,
    points: Option<f64>,
    num_comments: Option<f64>,
    comment_text: Option<String>,
    story_title: Option<String>,
}

#[derive(Deserialize)]
struct HitsPayload {
    hits: Option<Vec<Hit>>,
}

/// Algolia `advancedSyntax` parses quoted phrases and `-exclusions`; it has no `OR`.
const HN_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: false,
    site: false,
    in_url: false,
    in_title: false,
    in_text: false,
    filetype: false,
    date_range: false,
};

static P_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<p>").unwrap());
static LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a href="([^"]+)"[^>]*>([^<]*)</a>"#).unwrap());
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());

/// HN item HTML → markdown-ish text (omp `scrapers/hackernews.ts` `decodeHNText`).
fn decode_hn_text(html: &str) -> String {
    let s = P_RE.replace_all(html, "\n\n");
    let s = s
        .replace("</p>", "")
        .replace("<pre><code>", "\n```\n")
        .replace("</code></pre>", "\n```\n")
        .replace("<code>", "`")
        .replace("</code>", "`")
        .replace("<i>", "*")
        .replace("</i>", "*");
    let s = LINK_RE.replace_all(&s, "[$2]($1)");
    let s = TAG_RE.replace_all(&s, "");
    decode_html_entities(&s).trim().to_string()
}

/// Keywords plus `intitle:`/`intext:`/`inurl:` values (Algolia matches title, text, and URL in
/// one query). Empty for a directives-only query, which lists the top stories of the range.
fn keyword_query(parsed: &StructuredQuery) -> String {
    let scoped = parsed
        .in_title
        .iter()
        .chain(&parsed.in_text)
        .chain(&parsed.in_url)
        .map(|text| QueryTerm {
            text: text.clone(),
            ..Default::default()
        });
    let terms: Vec<QueryTerm> = parsed.terms.iter().cloned().chain(scoped).collect();
    if terms.is_empty() {
        return String::new();
    }
    format_query(
        &StructuredQuery {
            terms,
            ..parsed.clone()
        },
        &HN_QUERY_SYNTAX,
    )
}

/// JS `Number` text for epoch seconds.
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

fn epoch_seconds(date: &str) -> String {
    parse_date_ms(date).map_or_else(|| "NaN".into(), |ms| js_number(ms as f64 / 1000.0))
}

/// `created_at_i` bounds: `after:` inclusive, `before:` exclusive; without either, `recency`
/// sets the lower bound.
fn date_filters(parsed: &StructuredQuery, recency: Option<Recency>) -> Vec<String> {
    let start = parsed.after.clone().or_else(|| {
        recency
            .filter(|_| parsed.before.is_none())
            .map(recency_after_date)
    });
    let mut filters = Vec::new();
    if let Some(start) = start {
        filters.push(format!("created_at_i>={}", epoch_seconds(&start)));
    }
    if let Some(before) = &parsed.before {
        filters.push(format!("created_at_i<{}", epoch_seconds(before)));
    }
    filters
}

async fn fetch_hits(params: &SearchParams<'_>, url: &str) -> Result<Vec<Hit>, SearchError> {
    let cancel = &params.cx.cancel;
    let response = cancellable(
        cancel,
        client()
            .get(url)
            .header("Accept", "application/json")
            .send(),
    )
    .await??;
    let status = response.status();
    if !status.is_success() {
        let status = status.as_u16();
        let error_text =
            read_limited_text(response, "hackernews", MAX_ERROR_BYTES, true, cancel).await?;
        return Err(
            classify_provider_http_error("hackernews", status, &error_text)
                .unwrap_or_else(|| {
                    SearchProviderError::new(
                        "hackernews",
                        format!("Hacker News search error ({status}): {error_text}"),
                        Some(status),
                    )
                })
                .into(),
        );
    }
    let text = read_limited_text(response, "hackernews", MAX_RESPONSE_BYTES, false, cancel).await?;
    let data: HitsPayload = serde_json::from_str(&text).map_err(|_| {
        SearchProviderError::new(
            "hackernews",
            "Hacker News search returned invalid JSON",
            Some(502),
        )
    })?;
    Ok(data.hits.unwrap_or_default())
}

/// Score, discussion size, and submitter, then the submitted link and any text body.
fn story_snippet(hit: &Hit, text: Option<&str>) -> String {
    let mut stats = vec![
        format!("{} points", js_number(hit.points.unwrap_or(0.0))),
        format!("{} comments", js_number(hit.num_comments.unwrap_or(0.0))),
    ];
    if let Some(author) = hit.author.as_deref().filter(|a| !a.is_empty()) {
        stats.push(format!("by {author}"));
    }
    let stats = stats.join(", ");
    [Some(stats.as_str()), hit.url.as_deref(), text]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" — ")
}

fn comment_title(hit: &Hit) -> String {
    let by = match hit.author.as_deref().filter(|a| !a.is_empty()) {
        Some(a) => format!("Comment by {a}"),
        None => "Comment".into(),
    };
    match hit.story_title.as_deref().filter(|t| !t.is_empty()) {
        Some(t) => format!("{by} on: {t}"),
        None => by,
    }
}

/// Source linking the HN item page (not a story's submitted link), so results satisfy the `site:`
/// scope and `read` renders the discussion.
fn to_source(hit: &Hit, kind: Kind) -> Option<SearchSource> {
    let id = hit.object_id.as_deref().filter(|id| !id.is_empty())?;
    let url = format!("{HN_ITEM_URL}{id}");
    let html = match kind {
        Kind::Story => hit.story_text.as_deref(),
        Kind::Comment => hit.comment_text.as_deref(),
    };
    let text = html
        .filter(|h| !h.is_empty())
        .and_then(|h| normalize_search_text(&decode_hn_text(h)));
    let (title, snippet) = match kind {
        Kind::Story => (
            hit.title
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| url.clone()),
            Some(story_snippet(hit, text.as_deref())),
        ),
        Kind::Comment => (comment_title(hit), text),
    };
    Some(SearchSource {
        title,
        url,
        snippet,
        published_date: hit.created_at.clone(),
        age_seconds: hit.created_at.as_deref().and_then(date_to_age_seconds),
        author: hit.author.clone(),
    })
}

/// Stories lead and take half the slots, comments the rest; either backfills the other's shortfall.
fn merge_sources(
    mut stories: Vec<SearchSource>,
    comments: Vec<SearchSource>,
    count: usize,
) -> Vec<SearchSource> {
    stories.truncate(count.div_ceil(2).max(count.saturating_sub(comments.len())));
    let rest = count - stories.len();
    stories.extend(comments.into_iter().take(rest));
    stories
}

async fn search_hacker_news(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let parsed = params.parsed;
    let count = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    ) as usize;
    let keywords = keyword_query(parsed);
    let query = {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("query", &keywords)
            .append_pair("advancedSyntax", "true")
            .append_pair("hitsPerPage", &count.to_string());
        // `OR` alternatives stop being required; hits matching more of them rank first.
        let optional: Vec<&str> = parsed
            .terms
            .iter()
            .filter(|t| t.group.is_some() && !t.negated)
            .map(|t| t.text.as_str())
            .collect();
        if !optional.is_empty() {
            query.append_pair("optionalWords", &optional.join(" "));
        }
        let filters = date_filters(parsed, params.recency);
        if !filters.is_empty() {
            query.append_pair("numericFilters", &filters.join(","));
        }
        query.finish()
    };

    let search = |kind: Kind| {
        let url = format!("{HN_SEARCH_URL}?{query}&tags={}", kind.tag());
        async move {
            let hits = fetch_hits(params, &url).await?;
            Ok::<_, SearchError>(
                hits.iter()
                    .filter_map(|h| to_source(h, kind))
                    .collect::<Vec<_>>(),
            )
        }
    };
    // Stories and comments rank on separate scales; comments carry no score, so a keyword-less
    // listing is stories only.
    let (stories, comments) = if keywords.is_empty() {
        (search(Kind::Story).await?, Vec::new())
    } else {
        futures::try_join!(search(Kind::Story), search(Kind::Comment))?
    };
    Ok(SearchResponse {
        provider: "hackernews".into(),
        sources: merge_sources(stories, comments, count),
        ..Default::default()
    })
}

/// Hacker News stories and comments (HN Search API, no API key).
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "hackernews"
    }
    fn label(&self) -> &'static str {
        "Hacker News"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            tokio::time::timeout(params.timeout, search_hacker_news(params))
                .await
                .unwrap_or_else(|_| Err(SearchError::Other("The operation timed out.".into())))
        }
        .boxed()
    }
}
