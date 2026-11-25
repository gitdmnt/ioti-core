//! Provider chain with fallback (omp `web/search/index.ts` `executeSearch`, the xAI chain helpers of
//! `providers/xai.ts`, and the failure formatting of `provider.ts`).
//!
//! The chain is the db setting `web_search_chain` (entries `web/<engine>`, `web/hosted`, or a chat
//! model `provider/id`), else omp's `web` role defaults. User-configured entries are explicit: an
//! unavailable explicit entry records a failure instead of being skipped.

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use router::Model;

use super::provider::{SearchParams, SearchProvider};
use super::providers;
use super::query::{StructuredQuery, apply_query_constraints, parse_search_query};
use super::types::{
    DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS, MAX_WEB_SEARCH_TIMEOUT_SECONDS, Recency, SearchError,
    SearchProviderError, SearchResponse, provider_label,
};
use crate::web::services::x::{is_x_host, x_handle};
use crate::web::{WebCx, WebEnv};

/// `web_search` system prompt (omp `prompts/system/web-search.md`).
pub const WEB_SEARCH_SYSTEM_PROMPT: &str = include_str!("system-prompt.md");

/// omp `role-defaults "web"`.
pub const DEFAULT_WEB_SEARCH_CHAIN: &[&str] = &[
    "web/parallel",
    "web/hosted",
    "web/exa",
    "web/firecrawl",
    "web/searxng",
    "web/startpage",
    "web/duckduckgo",
    "web/ecosia",
    "web/google",
    "web/mojeek",
    "web/public",
];

/// pi-catalog `DEFAULT_MODEL_PROVIDER_ORDER`.
const DEFAULT_MODEL_PROVIDER_ORDER: &[&str] = &[
    "openai-codex",
    "anthropic",
    "openai",
    "google-gemini-cli",
    "google",
    "google-vertex",
    "kimi-code",
    "moonshot",
    "qwen-portal",
    "alibaba-token-plan",
    "zai",
    "xai-oauth",
    "xai",
    "mistral",
    "deepseek",
    "groq",
    "fireworks",
    "cerebras",
    "baseten",
    "deepinfra",
    "openrouter",
    "aimlapi",
    "together",
    "alibaba-coding-plan",
    "umans",
    "google-antigravity",
    "opencode-zen",
    "gitlab-duo",
    "opencode-go",
    "kilo",
    "vercel-ai-gateway",
    "cloudflare-ai-gateway",
    "nanogpt",
    "github-copilot",
];

/// Providers serving xAI models.
const XAI_PROVIDERS: &[&str] = &["xai", "xai-oauth"];
/// KDL `default-model` of both xAI providers.
const XAI_DEFAULT_MODEL: &str = "grok-4.6";

/// `web_search` tool arguments.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct SearchQueryParams {
    pub query: String,
    pub recency: Option<Recency>,
    pub limit: Option<u32>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub num_search_results: Option<u32>,
}

#[derive(Clone, Debug)]
enum Target {
    /// `web/<engine>`.
    Engine(&'static str),
    /// Unexpanded `web/hosted`.
    Hosted,
    /// Chat model with its grounding backend (`Compat::web_search`).
    Model {
        model: Box<Model>,
        grounding: Option<String>,
    },
}

#[derive(Clone, Debug)]
struct Candidate {
    target: Target,
    explicit: bool,
}

impl Candidate {
    fn grounding(&self) -> Option<&str> {
        match &self.target {
            Target::Model { grounding, .. } => grounding.as_deref(),
            _ => None,
        }
    }

    fn provider(&self) -> &str {
        match &self.target {
            Target::Model { model, .. } => &model.provider,
            _ => "web",
        }
    }

    /// omp `{ id: model.id, label: model.name }`.
    fn meta(&self) -> (String, String) {
        match &self.target {
            Target::Engine(id) => (id.to_string(), provider_label(id).to_string()),
            Target::Hosted => ("hosted".into(), "Hosted".into()),
            Target::Model { model, .. } => (model.id.clone(), model.name.clone()),
        }
    }
}

fn model_candidate(env: &WebEnv, model: Model, explicit: bool) -> Candidate {
    let grounding = env.catalog.compat(&model).web_search;
    Candidate {
        target: Target::Model {
            model: Box::new(model),
            grounding,
        },
        explicit,
    }
}

/// Resolve one chain entry; unknown entries drop out like omp's role-chain resolution.
fn resolve_entry(env: &WebEnv, entry: &str, explicit: bool) -> Option<Candidate> {
    let entry = entry.trim();
    if let Some(id) = entry.strip_prefix("web/") {
        if id == "hosted" {
            return Some(Candidate {
                target: Target::Hosted,
                explicit,
            });
        }
        let id = providers::ENGINE_IDS.iter().find(|e| **e == id)?;
        return Some(Candidate {
            target: Target::Engine(id),
            explicit,
        });
    }
    env.catalog
        .get(entry)
        .map(|m| model_candidate(env, m, explicit))
}

fn resolve_chain(env: &WebEnv) -> Vec<Candidate> {
    match env.setting::<Vec<String>>("web_search_chain") {
        Some(entries) => entries
            .iter()
            .filter_map(|e| resolve_entry(env, e, true))
            .collect(),
        None => DEFAULT_WEB_SEARCH_CHAIN
            .iter()
            .filter_map(|e| resolve_entry(env, e, false))
            .collect(),
    }
}

/// omp `resolveConfiguredModelTarget`: `provider/id`, else an id on the current model's provider.
fn resolve_configured_target(env: &WebEnv, target: Option<&str>, current: &Model) -> Option<Model> {
    let target = target?.trim();
    if target.is_empty() {
        return None;
    }
    if target.contains('/')
        && let Some(m) = env.catalog.get(target)
    {
        return Some(m);
    }
    env.catalog.get(&format!("{}/{target}", current.provider))
}

/// Expand `web/hosted` into the session model's `web_search_model` swap, then the session model,
/// keeping those that can search. Left unexpanded when neither can.
fn expand_hosted_candidate(env: &WebEnv, candidate: Candidate) -> Vec<Candidate> {
    let (Target::Hosted, Some(session)) = (&candidate.target, env.model.as_ref()) else {
        return vec![candidate];
    };
    let compat = env.catalog.compat(session);
    let swap = resolve_configured_target(env, compat.web_search_model.as_deref(), session)
        .filter(|s| !(s.provider == session.provider && s.id == session.id));
    let out: Vec<Candidate> = swap
        .into_iter()
        .chain(std::iter::once(session.clone()))
        .map(|m| model_candidate(env, m, candidate.explicit))
        .filter(|c| c.grounding().is_some())
        .collect();
    if out.is_empty() { vec![candidate] } else { out }
}

/// pi-catalog `buildModelProviderPriorityRank(modelProviderOrder)`.
fn provider_priority_rank(env: &WebEnv) -> Vec<String> {
    let configured = env
        .setting::<Vec<String>>("modelProviderOrder")
        .unwrap_or_default();
    let mut rank: Vec<String> = Vec::new();
    for p in configured
        .iter()
        .map(String::as_str)
        .chain(DEFAULT_MODEL_PROVIDER_ORDER.iter().copied())
    {
        let p = p.trim().to_lowercase();
        if !p.is_empty() && !rank.contains(&p) {
            rank.push(p);
        }
    }
    rank
}

fn rank_of(rank: &[String], provider: &str) -> usize {
    let p = provider.to_lowercase();
    rank.iter().position(|r| *r == p).unwrap_or(usize::MAX)
}

/// Reorder the xAI-grounded entries by provider priority (`modelProviderOrder`, then the built-in
/// order, which ranks `xai-oauth` above `xai`). Other entries keep their slots.
fn rank_xai_providers<T: Clone>(
    env: &WebEnv,
    items: Vec<T>,
    is_xai: impl Fn(&T) -> bool,
    provider: impl Fn(&T) -> String,
) -> Vec<T> {
    let rank = provider_priority_rank(env);
    let mut ranked: Vec<T> = items.iter().filter(|i| is_xai(i)).cloned().collect();
    ranked.sort_by_key(|i| rank_of(&rank, &provider(i)));
    let mut next = ranked.into_iter();
    items
        .into_iter()
        .map(|i| {
            if is_xai(&i) {
                next.next().unwrap_or(i)
            } else {
                i
            }
        })
        .collect()
}

/// X's author operator: `from:jack`, `from:@jack`.
static FROM_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^from:@?([A-Za-z0-9_]{1,15})$").unwrap());

/// Whether a `site:` value (`x.com/jack`) is on an X host.
fn is_x_site(site: &str) -> bool {
    is_x_host(site.split('/').next().unwrap_or(""))
}

/// Whether a query names an X author: a non-negated `from:` term or an account-scoped
/// `site:x.com/<handle>` (the allow list of omp `xHandleFilter`).
fn has_x_author(parsed: &StructuredQuery) -> bool {
    parsed
        .terms
        .iter()
        .any(|t| !t.phrase && !t.negated && FROM_PATTERN.is_match(&t.text))
        || parsed.sites.iter().any(|site| {
            let mut parts = site.split('/');
            let host = parts.next().unwrap_or("");
            is_x_host(host) && x_handle(parts.next()).is_some()
        })
}

/// Whether a query asks only for X posts: it names `from:` authors, or every `site:` is an X host.
pub fn targets_x(parsed: &StructuredQuery) -> bool {
    has_x_author(parsed) || (!parsed.sites.is_empty() && parsed.sites.iter().all(|s| is_x_site(s)))
}

/// xAI-grounded catalog models with credentials.
fn xai_grounded_pool(env: &WebEnv) -> Vec<Model> {
    env.catalog
        .all()
        .into_iter()
        .filter(|m| XAI_PROVIDERS.contains(&m.provider.as_str()))
        .filter(|m| env.auth.has_credentials(m))
        .filter(|m| env.catalog.compat(m).web_search.as_deref() == Some("xai"))
        .collect()
}

/// Whether X search can run: an xAI-grounded model with credentials exists.
pub fn x_search_available(env: &WebEnv) -> bool {
    !xai_grounded_pool(env).is_empty()
}

/// omp `pickDefaultAvailableModel` over xAI models: the provider default on the highest-priority
/// provider, else the first model.
fn pick_default_xai(models: &[Model]) -> Option<Model> {
    let rank: Vec<String> = DEFAULT_MODEL_PROVIDER_ORDER
        .iter()
        .map(|s| s.to_string())
        .collect();
    models
        .iter()
        .filter(|m| m.id == XAI_DEFAULT_MODEL)
        .min_by_key(|m| rank_of(&rank, &m.provider))
        .or_else(|| models.first())
        .cloned()
}

/// xAI models for X-only searches: the chain's xAI-grounded candidates plus the provider default
/// swapped to its `web_search_model`, ranked by provider priority. Empty without xAI credentials.
pub fn xai_model_chain(env: &WebEnv) -> Vec<Model> {
    let mut models: Vec<Model> = resolve_chain(env)
        .into_iter()
        .filter_map(|c| match c.target {
            Target::Model { model, grounding } if grounding.as_deref() == Some("xai") => {
                Some(*model)
            }
            _ => None,
        })
        .collect();
    let grounded = xai_grounded_pool(env);
    if let Some(fallback) = pick_default_xai(&grounded) {
        let swap = env.catalog.compat(&fallback).web_search_model;
        let runner = resolve_configured_target(env, swap.as_deref(), &fallback)
            .filter(|s| {
                grounded
                    .iter()
                    .any(|g| g.provider == s.provider && g.id == s.id)
            })
            .unwrap_or(fallback);
        if !models
            .iter()
            .any(|m| m.provider == runner.provider && m.id == runner.id)
        {
            models.push(runner);
        }
    }
    rank_xai_providers(env, models, |_| true, |m| m.provider.clone())
}

/// Move the chain's xAI-grounded candidates to the front, or prepend [`xai_model_chain`].
fn prefer_xai(env: &WebEnv, chain: Vec<Candidate>) -> Vec<Candidate> {
    let (xai, rest): (Vec<_>, Vec<_>) = chain
        .into_iter()
        .partition(|c| c.grounding() == Some("xai"));
    if !xai.is_empty() {
        return xai.into_iter().chain(rest).collect();
    }
    xai_model_chain(env)
        .into_iter()
        .map(|m| model_candidate(env, m, false))
        .chain(rest)
        .collect()
}

fn is_hacker_news(c: &Candidate) -> bool {
    matches!(c.target, Target::Engine("hackernews"))
}

/// Move `web/hackernews` to the front, or prepend it as an automatic candidate.
fn prefer_hacker_news(chain: Vec<Candidate>) -> Vec<Candidate> {
    let (hn, rest): (Vec<_>, Vec<_>) = chain.into_iter().partition(is_hacker_news);
    if !hn.is_empty() {
        return hn.into_iter().chain(rest).collect();
    }
    std::iter::once(Candidate {
        target: Target::Engine("hackernews"),
        explicit: false,
    })
    .chain(rest)
    .collect()
}

// =============================================================================
// Output formatting
// =============================================================================

/// pi-utils `truncate` (character count, `…` ellipsis).
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// pi-utils `formatCount` for the fixed labels used here (`source`, `citation`, `question`).
fn format_count(label: &str, count: usize) -> String {
    format!("{count} {label}{}", if count == 1 { "" } else { "s" })
}

/// pi-utils `formatAge`.
fn format_age(age_seconds: Option<i64>) -> String {
    let Some(age) = age_seconds.filter(|a| *a != 0) else {
        return String::new();
    };
    let mins = age.div_euclid(60);
    let hours = mins.div_euclid(60);
    let days = hours.div_euclid(24);
    let (weeks, months) = (days.div_euclid(7), days.div_euclid(30));
    if months > 0 {
        format!("{months}mo ago")
    } else if weeks > 0 {
        format!("{weeks}w ago")
    } else if days > 0 {
        format!("{days}d ago")
    } else if hours > 0 {
        format!("{hours}h ago")
    } else if mins > 0 {
        format!("{mins}m ago")
    } else {
        "just now".into()
    }
}

/// omp `formatForLLM`: `notes` lead the output.
pub fn format_for_llm(response: &SearchResponse, notes: &[String]) -> String {
    let mut parts: Vec<String> = notes.iter().map(|n| format!("Note: {n}")).collect();
    if let Some(answer) = response.answer.as_deref().filter(|a| !a.is_empty()) {
        parts.push(answer.to_string());
        if !response.sources.is_empty() {
            parts.push("\n## Sources".into());
            parts.push(format_count("source", response.sources.len()));
        }
    }
    for (i, src) in response.sources.iter().enumerate() {
        let mut age = format_age(src.age_seconds);
        if age.is_empty() {
            age = src.published_date.clone().unwrap_or_default();
        }
        let age_part = if age.is_empty() {
            String::new()
        } else {
            format!(" ({age})")
        };
        parts.push(format!(
            "[{}] {}{age_part}\n    {}",
            i + 1,
            src.title,
            src.url
        ));
        if let Some(snippet) = src.snippet.as_deref().filter(|s| !s.is_empty()) {
            parts.push(format!("    {}", truncate(snippet, 240)));
        }
    }
    if !response.citations.is_empty() {
        parts.push("\n## Citations".into());
        parts.push(format_count("citation", response.citations.len()));
        for (i, c) in response.citations.iter().enumerate() {
            let title = if c.title.is_empty() { &c.url } else { &c.title };
            parts.push(format!("[{}] {title}\n    {}", i + 1, c.url));
            if let Some(t) = c.cited_text.as_deref().filter(|t| !t.is_empty()) {
                parts.push(format!("    {}", truncate(t, 240)));
            }
        }
    }
    if !response.related_questions.is_empty() {
        parts.push("\n## Related".into());
        parts.push(format_count("question", response.related_questions.len()));
        parts.extend(response.related_questions.iter().map(|q| format!("- {q}")));
    }
    if !response.search_queries.is_empty() {
        parts.push(format!("Search queries: {}", response.search_queries.len()));
        parts.extend(
            response
                .search_queries
                .iter()
                .take(3)
                .map(|q| format!("- {}", truncate(q, 120))),
        );
    }
    parts.join("\n")
}

/// Longest failure reason a fallback note quotes.
const MAX_FALLBACK_REASON_CHARS: usize = 240;

/// One failed candidate, in attempt order.
pub struct SearchProviderFailure {
    pub id: String,
    pub label: String,
    pub error: SearchError,
}

/// omp `formatSearchProviderFailure`.
pub fn format_search_provider_failure(error: &SearchError) -> String {
    match error {
        SearchError::Provider(e) => {
            if e.provider == "anthropic" && e.status == Some(404) {
                return "Anthropic web search returned 404 (model or endpoint not found).".into();
            }
            match e.status {
                Some(s @ (401 | 403)) if e.provider != "zai" => format!(
                    "{} authorization failed ({s}). Check API key or base URL.",
                    provider_label(&e.provider)
                ),
                _ => e.message.clone(),
            }
        }
        e => e.to_string(),
    }
}

/// omp `formatSearchProviderFailures`.
pub fn format_search_provider_failures(failures: &[SearchProviderFailure]) -> String {
    failures
        .iter()
        .map(|f| format!("{}: {}", f.id, format_search_provider_failure(&f.error)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Note naming the candidates that failed before `served` answered; reasons flattened and capped.
fn fallback_notes(failures: &[SearchProviderFailure], served: &str) -> Vec<String> {
    if failures.is_empty() {
        return Vec::new();
    }
    let list: Vec<String> = failures
        .iter()
        .map(|f| {
            let flat = format_search_provider_failure(&f.error)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let reason = flat.strip_suffix('.').unwrap_or(&flat);
            format!(
                "{} failed ({})",
                f.label,
                truncate(reason, MAX_FALLBACK_REASON_CHARS)
            )
        })
        .collect();
    vec![format!("answered by {served} after {}", list.join(" and "))]
}

fn has_renderable_search_content(r: &SearchResponse) -> bool {
    r.answer.as_deref().is_some_and(|a| !a.trim().is_empty())
        || !r.sources.is_empty()
        || !r.citations.is_empty()
        || r.related_questions.iter().any(|q| !q.trim().is_empty())
        || r.search_queries.iter().any(|q| !q.trim().is_empty())
}

/// `providers.webSearchTimeoutSeconds`, default 60, capped at 300.
fn timeout(env: &WebEnv) -> Duration {
    let secs = env
        .setting::<f64>("providers.webSearchTimeoutSeconds")
        .filter(|s| s.is_finite() && *s > 0.0)
        .map_or(DEFAULT_WEB_SEARCH_TIMEOUT_SECONDS as f64, |s| {
            s.min(MAX_WEB_SEARCH_TIMEOUT_SECONDS as f64)
        });
    Duration::from_millis((secs * 1000.0).ceil() as u64)
}

/// One candidate attempt: `Ok(None)` skips an unavailable automatic candidate.
#[allow(clippy::too_many_arguments)]
async fn attempt(
    candidate: &Candidate,
    params: &SearchQueryParams,
    parsed: &StructuredQuery,
    timeout: Duration,
    failures: &[SearchProviderFailure],
    current: &mut Option<&'static dyn SearchProvider>,
    available_count: &mut usize,
    cx: &WebCx,
) -> Result<Option<String>, SearchError> {
    let (provider, model) = match &candidate.target {
        Target::Hosted => {
            if !candidate.explicit {
                return Ok(None);
            }
            return Err(SearchError::Other(
                "The session model has no web search grounding.".into(),
            ));
        }
        Target::Engine(id) => (
            providers::engine(id)
                .ok_or_else(|| SearchError::Other(format!("Unknown search provider: {id}")))?,
            None,
        ),
        Target::Model { model, grounding } => {
            let Some(g) = grounding else {
                return Err(SearchError::Other(format!(
                    "Model {}/{} does not support web search",
                    model.provider, model.id
                )));
            };
            let p = providers::grounded(g)
                .ok_or_else(|| SearchError::Other(format!("Unknown search provider: {g}")))?;
            (p, Some(&**model))
        }
    };
    *current = Some(provider);
    let available = if candidate.explicit {
        provider.is_explicitly_available(cx, model).await
    } else {
        provider.is_available(cx, model).await
    };
    if !available {
        if !candidate.explicit {
            return Ok(None);
        }
        return Err(SearchProviderError::new(
            provider.id(),
            format!(
                "{} web search is unavailable. Configure its credentials or select the automatic provider chain.",
                provider.label()
            ),
            None,
        )
        .into());
    }
    *available_count += 1;

    let sp = SearchParams {
        query: &params.query,
        parsed,
        limit: params.limit,
        recency: params.recency,
        system_prompt: WEB_SEARCH_SYSTEM_PROMPT,
        timeout,
        max_output_tokens: params.max_tokens,
        num_search_results: params.num_search_results,
        temperature: params.temperature,
        model,
        explicit: candidate.explicit,
        cx,
    };
    let mut response = provider.search(&sp).await?;

    // A host that silently drops the hosted search tool still answers from the model's weights;
    // without sources that answer is not a search result.
    if let Some(m) = model
        && response.sources.is_empty()
        && response.citations.is_empty()
    {
        return Err(SearchProviderError::new(
            provider.id(),
            format!(
                "{} returned no sources; {}/{} may not support hosted web search.",
                provider.label(),
                m.provider,
                m.id
            ),
            Some(204),
        )
        .into());
    }

    // Lenient constraint pass: enforce directives the provider could not honor natively, relaxing
    // any dimension that would wipe out every result. Citations/answer text stay untouched.
    let mut constraint_notes = Vec::new();
    if parsed.has_constraints && !response.sources.is_empty() {
        let filtered = apply_query_constraints(&response.sources, parsed);
        response.sources = filtered.sources;
        for label in filtered.dropped {
            constraint_notes.push(format!(
                "no results matched `{label}`; the constraint was relaxed"
            ));
        }
    }
    if !has_renderable_search_content(&response) {
        return Err(SearchProviderError::new(
            provider.id(),
            format!(
                "{} returned no renderable search content.",
                provider.label()
            ),
            Some(204),
        )
        .into());
    }
    let mut notes = fallback_notes(failures, provider.label());
    notes.extend(constraint_notes);
    Ok(Some(format_for_llm(&response, &notes)))
}

/// omp `executeSearch`. `Ok` is the formatted result; `Err` the message the tool prefixes with
/// `Error: `.
pub async fn execute_search(params: &SearchQueryParams, cx: &WebCx) -> Result<String, String> {
    let env = &cx.env;
    let parsed = parse_search_query(&params.query);
    let candidates: Vec<Candidate> = resolve_chain(env)
        .into_iter()
        .flat_map(|c| expand_hosted_candidate(env, c))
        .collect();
    let mut expanded = rank_xai_providers(
        env,
        candidates,
        |c| c.grounding() == Some("xai"),
        |c| c.provider().to_string(),
    );
    // Only xAI reaches X posts; X-only queries try it first even when the chain prefers another engine.
    if targets_x(&parsed) {
        expanded = prefer_xai(env, expanded);
    }
    // General engines index HN threads sparsely and late; a query whose every `site:` is Hacker
    // News tries the HN Search API first.
    let hn_only = !parsed.sites.is_empty()
        && parsed
            .sites
            .iter()
            .all(|s| s.split('/').next() == Some("news.ycombinator.com"));
    if hn_only {
        expanded = prefer_hacker_news(expanded);
    }

    let timeout = timeout(env);
    let mut failures: Vec<SearchProviderFailure> = Vec::new();
    let mut available_count = 0usize;
    let mut last_label: Option<String> = None;

    for candidate in &expanded {
        let (meta_id, meta_label) = candidate.meta();
        last_label = Some(meta_label.clone());
        let mut current = None;
        let result = attempt(
            candidate,
            params,
            &parsed,
            timeout,
            &failures,
            &mut current,
            &mut available_count,
            cx,
        )
        .await;
        if let Some(p) = current {
            last_label = Some(p.label().to_string());
        }
        match result {
            Ok(Some(text)) => return Ok(text),
            Ok(None) => continue,
            Err(error) => {
                // Surface user cancellation instead of masking it as a provider failure.
                if cx.cancel.is_cancelled() || matches!(error, SearchError::Aborted) {
                    return Err("Operation aborted".into());
                }
                let (id, label) = match current {
                    Some(p) => (p.id().to_string(), p.label().to_string()),
                    None => (meta_id, meta_label),
                };
                failures.push(SearchProviderFailure { id, label, error });
            }
        }
    }

    if available_count == 0 && failures.is_empty() {
        return Err("No web search model configured.".into());
    }
    let base = match failures.last() {
        Some(f) => format_search_provider_failure(&f.error),
        None => format!(
            "Unknown error from {}",
            last_label.as_deref().unwrap_or("web search provider")
        ),
    };
    Err(if failures.len() > 1 {
        format!(
            "All web search providers failed: {}",
            format_search_provider_failures(&failures)
        )
    } else {
        base
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::search::types::SearchSource;

    #[test]
    fn formats_answer_sources_and_notes() {
        let r = SearchResponse {
            provider: "parallel".into(),
            answer: Some("A".into()),
            sources: vec![SearchSource {
                title: "T".into(),
                url: "https://x.io".into(),
                snippet: Some("s".into()),
                age_seconds: Some(3 * 86_400),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            format_for_llm(&r, &["n".into()]),
            "Note: n\nA\n\n## Sources\n1 source\n[1] T (3d ago)\n    https://x.io\n    s"
        );
    }
}
