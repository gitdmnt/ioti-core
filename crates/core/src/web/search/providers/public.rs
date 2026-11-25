//! Public Web aggregate (omp `providers/public.ts`): fans out to every credential-free engine
//! and merges results by cross-engine consensus.

use std::collections::HashMap;
use std::pin::Pin;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use router::Model;

use super::{duckduckgo, ecosia, google, mojeek, startpage};
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::types::{
    SearchError, SearchProviderError, SearchResponse, SearchSource, provider_label,
};
use crate::web::search::utils::clamp_num_results;

/// Engines in merge-tiebreak order: Google-index engines lead, Mojeek's independent index breaks
/// remaining ties.
fn public_engines() -> [&'static dyn SearchProvider; 5] {
    [
        &startpage::Provider,
        &google::Provider,
        &duckduckgo::Provider,
        &ecosia::Provider,
        &mojeek::Provider,
    ]
}

/// Wider default window than single engines: consensus needs breadth.
const DEFAULT_NUM_RESULTS: u32 = 15;
const MAX_NUM_RESULTS: u32 = 30;
/// Past this, return as soon as at least one engine has answered.
const SOFT_DEADLINE: Duration = Duration::from_secs(5);
/// Past this, return whatever is in hand so one slow engine never pins the call.
const HARD_DEADLINE: Duration = Duration::from_secs(30);

/// Accumulator for one deduplicated URL across engines.
struct MergedSource {
    source: SearchSource,
    /// Engines that returned this URL — the primary ranking signal.
    engines: usize,
    best_rank: usize,
    order: usize,
}

/// Dedup key: lowercase host without `www.`, path without trailing slash, query kept, fragment
/// dropped.
fn dedup_key(raw: &str) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return raw.to_string();
    };
    let host = url.host_str().unwrap_or("").to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let mut path = url.path();
    if path.len() > 1 && path.ends_with('/') {
        path = &path[..path.len() - 1];
    }
    let search = url
        .query()
        .filter(|q| !q.is_empty())
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    format!("{host}{path}{search}")
}

fn merge_sources(merged: &mut HashMap<String, MergedSource>, sources: &[SearchSource]) {
    for (rank, source) in sources.iter().enumerate() {
        let key = dedup_key(&source.url);
        let order = merged.len();
        let Some(existing) = merged.get_mut(&key) else {
            merged.insert(
                key,
                MergedSource {
                    source: source.clone(),
                    engines: 1,
                    best_rank: rank,
                    order,
                },
            );
            continue;
        };
        existing.engines += 1;
        if rank < existing.best_rank {
            existing.best_rank = rank;
            existing.source.title = source.title.clone();
            existing.source.url = source.url.clone();
        }
        // Keep the most informative snippet regardless of which engine ranked it best.
        if let Some(snippet) = &source.snippet
            && snippet.len() > existing.source.snippet.as_ref().map_or(0, String::len)
        {
            existing.source.snippet = Some(snippet.clone());
        }
        if existing.source.published_date.is_none() {
            existing.source.published_date = source.published_date.clone();
        }
        if existing.source.age_seconds.is_none() {
            existing.source.age_seconds = source.age_seconds;
        }
    }
}

/// omp `formatSearchProviderFailure`.
fn format_failure(error: &SearchError) -> String {
    if let SearchError::Provider(e) = error {
        if e.provider == "anthropic" && e.status == Some(404) {
            return "Anthropic web search returned 404 (model or endpoint not found).".into();
        }
        if matches!(e.status, Some(401 | 403)) && e.provider != "zai" {
            return format!(
                "{} authorization failed ({}). Check API key or base URL.",
                provider_label(&e.provider),
                e.status.unwrap_or_default()
            );
        }
    }
    error.to_string()
}

/// Search every credential-free engine in parallel and rank merged URLs by consensus, then best
/// per-engine rank. Returns when all engines settle, at the soft deadline once one succeeded, or
/// at the hard deadline regardless; stragglers are cancelled. Fails only when every engine fails.
async fn search_public_web(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    ) as usize;
    let engines = public_engines();
    let straggler = WebCx {
        env: params.cx.env.clone(),
        cancel: params.cx.cancel.child_token(),
    };
    let engine_params = SearchParams {
        query: params.query,
        parsed: params.parsed,
        limit: params.limit,
        recency: params.recency,
        system_prompt: params.system_prompt,
        timeout: params.timeout,
        max_output_tokens: params.max_output_tokens,
        num_search_results: params.num_search_results,
        temperature: params.temperature,
        model: params.model,
        explicit: params.explicit,
        cx: &straggler,
    };

    let mut responses: Vec<Option<SearchResponse>> = (0..engines.len()).map(|_| None).collect();
    let mut failures: Vec<(&'static str, SearchError)> = Vec::new();
    {
        let mut pending: FuturesUnordered<_> = engines
            .iter()
            .enumerate()
            .map(|(i, engine)| engine.search(&engine_params).map(move |r| (i, r)))
            .collect();
        let mut succeeded = false;
        let mut record = |(i, result): (usize, Result<SearchResponse, SearchError>)| match result {
            Ok(response) => {
                responses[i] = Some(response);
                true
            }
            Err(e) => {
                failures.push((engines[i].id(), e));
                false
            }
        };
        let start = tokio::time::Instant::now();
        let soft = tokio::time::sleep_until(start + SOFT_DEADLINE);
        let mut soft: Pin<&mut _> = std::pin::pin!(soft);
        loop {
            tokio::select! {
                next = pending.next() => match next {
                    Some(done) => succeeded |= record(done),
                    None => break,
                },
                _ = &mut soft => break,
            }
        }
        if !pending.is_empty() && !succeeded {
            let hard = tokio::time::sleep_until(start + HARD_DEADLINE.max(SOFT_DEADLINE));
            let mut hard = std::pin::pin!(hard);
            loop {
                tokio::select! {
                    next = pending.next() => match next {
                        Some(done) => if record(done) { break },
                        None => break,
                    },
                    _ = &mut hard => break,
                }
            }
        }
        straggler.cancel.cancel();
    }
    if params.cx.cancel.is_cancelled() {
        return Err(SearchError::Aborted);
    }

    // Merge in engine-priority order (not settlement order) so tiebreaks stay deterministic.
    let mut merged: HashMap<String, MergedSource> = HashMap::new();
    for response in responses.iter().flatten() {
        merge_sources(&mut merged, &response.sources);
    }
    if merged.is_empty() && failures.len() == engines.len() {
        let summary = failures
            .iter()
            .map(|(id, e)| format!("{id}: {}", format_failure(e)))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(SearchProviderError::new(
            "public",
            format!("All public engines failed: {summary}"),
            Some(503),
        )
        .into());
    }
    let mut entries: Vec<MergedSource> = merged.into_values().collect();
    entries.sort_by(|a, b| {
        b.engines
            .cmp(&a.engines)
            .then(a.best_rank.cmp(&b.best_rank))
            .then(a.order.cmp(&b.order))
    });
    Ok(SearchResponse {
        provider: "public".into(),
        sources: entries
            .into_iter()
            .take(num_results)
            .map(|e| e.source)
            .collect(),
        ..Default::default()
    })
}

/// Aggregate over every credential-free engine. Explicit-only: fanning out to all five scrapers
/// is a deliberate choice, never an implicit fallback.
pub struct Provider;

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "public"
    }
    fn label(&self) -> &'static str {
        "Public Web"
    }
    fn is_available<'a>(&'a self, _: &'a WebCx, _: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async { false }.boxed()
    }
    fn is_explicitly_available<'a>(
        &'a self,
        _: &'a WebCx,
        _: Option<&'a Model>,
    ) -> BoxFuture<'a, bool> {
        async { true }.boxed()
    }
    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        async move {
            tokio::time::timeout(params.timeout, search_public_web(params))
                .await
                .unwrap_or_else(|_| Err(SearchError::Other("The operation timed out.".into())))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_by_consensus() {
        let src = |url: &str, snippet: Option<&str>| SearchSource {
            title: url.into(),
            url: url.into(),
            snippet: snippet.map(Into::into),
            ..Default::default()
        };
        let mut merged = HashMap::new();
        merge_sources(
            &mut merged,
            &[
                src("https://a.com/x", None),
                src("https://b.com/", Some("b")),
            ],
        );
        merge_sources(
            &mut merged,
            &[
                src("https://www.B.com", Some("longer b")),
                src("https://c.com/#f", None),
            ],
        );
        let b = &merged["b.com/"];
        assert_eq!((b.engines, b.best_rank), (2, 0));
        assert_eq!(b.source.url, "https://www.B.com");
        assert_eq!(b.source.snippet.as_deref(), Some("longer b"));
        assert_eq!(dedup_key("https://c.com/#f"), "c.com/");
        assert_eq!(dedup_key("https://WWW.d.com/p/?q=1#x"), "d.com/p?q=1");
    }
}
