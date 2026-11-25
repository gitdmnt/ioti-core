//! Kagi web search (omp `providers/kagi.ts`): adapts the Kagi service client to `SearchResponse`.

use futures::FutureExt;
use futures::future::BoxFuture;
use router::Model;

use super::utils::{classify_provider_http_error, to_search_sources};
use crate::web::WebCx;
use crate::web::search::provider::{SearchParams, SearchProvider};
use crate::web::search::query::{GOOGLE_QUERY_SYNTAX, format_query};
use crate::web::search::types::{SearchError, SearchResponse, SearchSource};
use crate::web::search::utils::clamp_num_results;
use crate::web::services::kagi::{KagiSearchOptions, search_with_kagi};

const DEFAULT_NUM_RESULTS: u32 = 10;
const MAX_NUM_RESULTS: u32 = 40;

pub struct Provider;

async fn search_kagi(params: &SearchParams<'_>) -> Result<SearchResponse, SearchError> {
    let num_results = clamp_num_results(
        params.num_search_results.or(params.limit),
        DEFAULT_NUM_RESULTS,
        MAX_NUM_RESULTS,
    );
    // Kagi understands the classic Google operator set: canonicalize directives and pass them through.
    let parsed = params.parsed;
    let query = if parsed.has_directives {
        format_query(parsed, &GOOGLE_QUERY_SYNTAX)
    } else {
        params.query.to_string()
    };
    let options = KagiSearchOptions {
        limit: Some(num_results),
        recency: params.recency,
        timeout: Some(params.timeout),
    };
    let result = match search_with_kagi(&query, &options, params.cx).await {
        Ok(r) => r,
        Err(SearchError::Provider(e)) => {
            if let Some(status) = e.status
                && let Some(classified) = classify_provider_http_error("kagi", status, &e.message)
            {
                return Err(classified.into());
            }
            return Err(SearchError::Provider(e));
        }
        Err(e) => return Err(e),
    };
    let sources = result
        .sources
        .into_iter()
        .map(|s| SearchSource {
            title: s.title,
            url: s.url,
            snippet: s.snippet,
            published_date: s.published_date,
            ..Default::default()
        })
        .collect();
    Ok(SearchResponse {
        provider: "kagi".into(),
        sources: to_search_sources(sources, num_results as usize),
        related_questions: result.related_questions,
        request_id: Some(result.request_id),
        answer: result.answer,
        ..Default::default()
    })
}

impl SearchProvider for Provider {
    fn id(&self) -> &'static str {
        "kagi"
    }

    fn label(&self) -> &'static str {
        "Kagi"
    }

    fn is_available<'a>(&'a self, cx: &'a WebCx, _model: Option<&'a Model>) -> BoxFuture<'a, bool> {
        async move { cx.env.credential("kagi").await.is_some() }.boxed()
    }

    fn search<'a>(
        &'a self,
        params: &'a SearchParams<'a>,
    ) -> BoxFuture<'a, Result<SearchResponse, SearchError>> {
        search_kagi(params).boxed()
    }
}
