//! HTML-side helpers of the fetch pipeline (omp `tools/fetch.ts`): llms.txt candidates, content
//! negotiation, alternate links, feed rendering, and the reader-backend chain with its quality gates.

use std::sync::LazyLock;
use std::time::Duration;

use html_to_markdown_rs::{ConversionOptions, HiddenContent, PreprocessingOptions};
use regex::Regex;
use roxmltree::Node as XmlNode;

use super::binary::{filename_extension_hint, is_convertible_extension};
use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, cancellable, client, load_page, looks_like_html, mime_of,
};
use crate::web::search::types::SearchError;
use crate::web::services::firecrawl::{find_firecrawl_api_key, scrape_with_firecrawl};
use crate::web::services::parallel::{
    ParallelExtractOptions, extract_with_parallel, find_parallel_api_key,
    get_parallel_extract_content,
};

// =============================================================================
// llms.txt and content negotiation
// =============================================================================

/// llms.txt candidates scoped to the requested URL, deepest scope first.
pub fn build_llm_endpoint_candidates(url: &str) -> Vec<String> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Vec::new();
    };
    let origin = parsed.origin().ascii_serialization();
    let pathname = parsed.path();
    if pathname == "/" {
        return vec![
            format!("{origin}/.well-known/llms.txt"),
            format!("{origin}/llms.txt"),
            format!("{origin}/llms.md"),
        ];
    }
    let segments: Vec<&str> = pathname
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let scope_depth = if pathname.ends_with('/') {
        segments.len()
    } else {
        segments.len().saturating_sub(1).max(1)
    };
    let mut endpoints = Vec::new();
    for depth in (1..=scope_depth.min(segments.len())).rev() {
        let scope = format!("/{}/", segments[..depth].join("/"));
        endpoints.push(format!("{origin}{scope}llms.txt"));
        endpoints.push(format!("{origin}{scope}llms.md"));
    }
    endpoints
}

pub struct LlmEndpointResult {
    pub content: String,
    pub endpoint: String,
    pub final_url: String,
    pub truncated: bool,
}

/// First llms.txt/llms.md candidate with substantial non-HTML content.
pub async fn try_llm_endpoints(
    url: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<LlmEndpointResult>, Aborted> {
    for endpoint in build_llm_endpoint_candidates(url) {
        if cx.cancel.is_cancelled() {
            return Ok(None);
        }
        let result = load_page(
            &endpoint,
            &LoadPageOptions::timeout(timeout.min(5.0)),
            &cx.cancel,
        )
        .await?;
        if result.ok && result.content.trim().len() > 100 && !looks_like_html(&result.content) {
            return Ok(Some(LlmEndpointResult {
                content: result.content,
                endpoint,
                final_url: result.final_url,
                truncated: result.truncated,
            }));
        }
    }
    Ok(None)
}

pub struct NegotiatedContent {
    pub content: String,
    pub content_type: String,
    pub final_url: String,
    pub truncated: bool,
}

/// Ask for markdown/plain text via `Accept`; `None` unless the server answers with it.
pub async fn try_content_negotiation(
    url: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<NegotiatedContent>, Aborted> {
    if cx.cancel.is_cancelled() {
        return Ok(None);
    }
    let opts = LoadPageOptions::timeout(timeout)
        .header("Accept", "text/markdown, text/plain;q=0.9, text/html;q=0.8");
    let result = load_page(url, &opts, &cx.cancel).await?;
    if !result.ok {
        return Ok(None);
    }
    let mime = mime_of(&result.content_type);
    if (mime.contains("markdown") || mime == "text/plain") && !looks_like_html(&result.content) {
        return Ok(Some(NegotiatedContent {
            content: result.content,
            content_type: result.content_type,
            final_url: result.final_url,
            truncated: result.truncated,
        }));
    }
    Ok(None)
}

// =============================================================================
// Alternate links
// =============================================================================

/// One HTML attribute of a tag string.
fn get_html_attribute(tag: &str, attribute: &str) -> Option<String> {
    let re = Regex::new(&format!(
        r#"(?i)\b{attribute}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>]+))"#
    ))
    .ok()?;
    let c = re.captures(tag)?;
    Some(
        c.get(1)
            .or(c.get(2))
            .or(c.get(3))
            .map_or("", |m| m.as_str())
            .trim()
            .to_string(),
    )
}

fn floor_char(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Bounded `<head>` markup, avoiding a whole-page scan.
fn extract_head_html(html: &str) -> &str {
    static HEAD_OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<head[\s>]").unwrap());
    static HEAD_CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</head\s*>").unwrap());
    let window = &html[..floor_char(html, 256 * 1024)];
    let Some(start) = HEAD_OPEN.find(window).map(|m| m.start()) else {
        return &html[..floor_char(html, 32 * 1024)];
    };
    let tag_end = html[start..].find('>').map(|i| start + i);
    let Some(tag_end) = tag_end.filter(|e| e - start <= 4096) else {
        return &html[start..floor_char(html, start + 32 * 1024)];
    };
    let tail = &html[tag_end + 1..floor_char(html, tag_end + 1 + 128 * 1024)];
    match HEAD_CLOSE.find(tail) {
        // No close tag in the window: the head may run longer, so keep everything scanned.
        None => &html[start..tag_end + 1 + tail.len()],
        Some(m) => &html[start..tag_end + 1 + m.end()],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlternateKind {
    Markdown,
    Feed,
}

/// Page-specific `<link rel="alternate">` markdown and feed representations; site-wide feeds
/// and alternates for other paths are skipped.
pub fn parse_alternate_links(html: &str, page_url: &str) -> Vec<(String, AlternateKind)> {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<link\b[^>]*>").unwrap());
    let mut links = Vec::new();
    let Ok(page) = url::Url::parse(page_url) else {
        return links;
    };
    let page_path = page
        .path()
        .strip_suffix('/')
        .unwrap_or(page.path())
        .to_string();
    for m in LINK.find_iter(extract_head_html(html)) {
        let tag = m.as_str();
        let rel = get_html_attribute(tag, "rel")
            .unwrap_or_default()
            .to_lowercase();
        if !rel.split_whitespace().any(|t| t == "alternate") {
            continue;
        }
        let Some(href) = get_html_attribute(tag, "href").filter(|h| !h.is_empty()) else {
            continue;
        };
        let ty = get_html_attribute(tag, "type")
            .unwrap_or_default()
            .to_lowercase();
        if href.contains("RecentChanges")
            || href.contains("Special:")
            || href.contains("/feed/")
            || href.contains("action=feed")
        {
            continue;
        }
        let Ok(alt) = page.join(&href) else { continue };
        let alt_path = alt.path();
        let page_specific = alt_path == page_path
            || (!page_path.is_empty()
                && (alt_path.starts_with(&format!("{page_path}/"))
                    || alt_path.starts_with(&format!("{page_path}."))));
        if !page_specific {
            continue;
        }
        if ty.contains("markdown") {
            links.push((href, AlternateKind::Markdown));
        } else if !page_path.is_empty()
            && (ty.contains("rss") || ty.contains("atom") || ty.contains("feed"))
        {
            links.push((href, AlternateKind::Feed));
        }
    }
    links
}

// =============================================================================
// Feeds
// =============================================================================

/// Strip CDATA wrappers, decode the basic entities and drop tags.
fn clean_feed_text(text: &str) -> String {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    let t = text
        .replace("<![CDATA[", "")
        .replace("]]>", "")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"");
    TAG.replace_all(&t, "").trim().to_string()
}

/// First descendant element of `parent` named `name` in the feed's own (default) namespace.
fn select_first<'a, 'i>(parent: XmlNode<'a, 'i>, name: &str) -> Option<XmlNode<'a, 'i>> {
    let ns = parent.document().root_element().tag_name().namespace();
    parent.descendants().skip(1).find(|n| {
        n.is_element()
            && n.tag_name().name() == name
            && (n.tag_name().namespace().is_none() || n.tag_name().namespace() == ns)
    })
}

fn select_all<'a, 'i>(
    parent: XmlNode<'a, 'i>,
    name: &'a str,
) -> impl Iterator<Item = XmlNode<'a, 'i>> {
    let ns = parent.document().root_element().tag_name().namespace();
    parent.descendants().skip(1).filter(move |n| {
        n.is_element()
            && n.tag_name().name() == name
            && (n.tag_name().namespace().is_none() || n.tag_name().namespace() == ns)
    })
}

/// Cleaned `textContent` of the first `name` under `parent`; empty when absent.
fn feed_field(parent: XmlNode<'_, '_>, name: &str) -> String {
    clean_feed_text(
        &select_first(parent, name)
            .map(|e| {
                e.descendants()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect::<String>()
            })
            .unwrap_or_default(),
    )
}

/// First 500 characters, `...` appended when cut.
fn clip_500(text: &str) -> String {
    match text.char_indices().nth(500) {
        Some((i, _)) => format!("{}...", &text[..i]),
        None => text.to_string(),
    }
}

/// RSS/Atom → markdown (first `max_items` entries); anything else comes back unchanged.
pub fn parse_feed_to_markdown(content: &str, max_items: usize) -> String {
    let Ok(doc) = roxmltree::Document::parse_with_options(
        content,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    ) else {
        return content.to_string();
    };
    let root = doc.root();
    if let Some(channel) = select_first(root, "channel") {
        let title = Some(feed_field(channel, "title"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "RSS Feed".into());
        let mut md = format!("# {title}\n\n");
        for item in select_all(channel, "item").take(max_items) {
            let item_title = Some(feed_field(item, "title"))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Untitled".into());
            let link = feed_field(item, "link");
            let pub_date = feed_field(item, "pubDate");
            let desc = feed_field(item, "description");
            md.push_str(&format!("## {item_title}\n"));
            if !pub_date.is_empty() {
                md.push_str(&format!("*{pub_date}*\n\n"));
            }
            if !desc.is_empty() {
                md.push_str(&format!("{}\n\n", clip_500(&desc)));
            }
            if !link.is_empty() {
                md.push_str(&format!("[Read more]({link})\n\n"));
            }
            md.push_str("---\n\n");
        }
        return md;
    }
    if let Some(feed) = select_first(root, "feed") {
        let title = Some(feed_field(feed, "title"))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Atom Feed".into());
        let mut md = format!("# {title}\n\n");
        for entry in select_all(feed, "entry").take(max_items) {
            let entry_title = Some(feed_field(entry, "title"))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Untitled".into());
            let link = select_first(entry, "link")
                .and_then(|l| l.attribute("href"))
                .unwrap_or("")
                .to_string();
            let updated = feed_field(entry, "updated");
            let summary = Some(feed_field(entry, "summary"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| feed_field(entry, "content"));
            md.push_str(&format!("## {entry_title}\n"));
            if !updated.is_empty() {
                md.push_str(&format!("*{updated}*\n\n"));
            }
            if !summary.is_empty() {
                md.push_str(&format!("{}\n\n", clip_500(&summary)));
            }
            if !link.is_empty() {
                md.push_str(&format!("[Read more]({link})\n\n"));
            }
            md.push_str("---\n\n");
        }
        return md;
    }
    content.to_string()
}

// =============================================================================
// Reader chain
// =============================================================================

/// Cap on one remote reader request, so a stalled endpoint cannot eat the whole budget.
const REMOTE_READER_MAX: Duration = Duration::from_secs(10);
/// Reader output at or under this many characters is no rendering of the page.
pub const MIN_RENDERED_CHARS: usize = 100;
/// Wording of a page that shows nothing until JavaScript runs.
const JS_GATE_PHRASES: [&str; 6] = [
    "enable javascript",
    "javascript required",
    "javascript is required",
    "turn on javascript",
    "please enable javascript",
    "browser not supported",
];
/// Bot-wall wording a remote reader may be served.
const BLOCK_PAGE_PHRASES: [&str; 4] = [
    "blocked by network security",
    "verify you are human",
    "are you a robot",
    "access to this page has been denied",
];
const BLOCK_PAGE_MAX_CHARS: usize = 2048;

/// Reader backends for `render_html_to_text`, in default priority order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchProvider {
    Native,
    Trafilatura,
    Lynx,
    Parallel,
    Firecrawl,
    Jina,
}

impl FetchProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Trafilatura => "trafilatura",
            Self::Lynx => "lynx",
            Self::Parallel => "parallel",
            Self::Firecrawl => "firecrawl",
            Self::Jina => "jina",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        FETCH_PROVIDER_ORDER
            .into_iter()
            .find(|p| p.as_str() == value)
    }

    /// Fetches the URL from its own servers, so a wall refusing this host may let it in.
    fn is_remote(self) -> bool {
        REMOTE_FETCH_PROVIDERS.contains(&self)
    }
}

pub const FETCH_PROVIDER_ORDER: [FetchProvider; 6] = [
    FetchProvider::Native,
    FetchProvider::Trafilatura,
    FetchProvider::Lynx,
    FetchProvider::Parallel,
    FetchProvider::Firecrawl,
    FetchProvider::Jina,
];
pub const REMOTE_FETCH_PROVIDERS: [FetchProvider; 3] = [
    FetchProvider::Parallel,
    FetchProvider::Firecrawl,
    FetchProvider::Jina,
];

/// Markdown image with an inline `data:` destination (optional title); the alt text is kept.
static DATA_URI_IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)!\[((?:\\.|[^\\\]])*)\]\(\s*(?:<data:[^>]*>|data:[^)\s]*)(?:\s+(?:"(?:\\.|[^\\"])*"|'(?:\\.|[^\\'])*'|\((?:\\.|[^\\)])*\)))?\s*\)"#,
    )
    .unwrap()
});

/// Drop inline `data:` image payloads (unreadable, and often larger than the article).
pub fn strip_data_uri_images(markdown: &str) -> String {
    DATA_URI_IMAGE_RE
        .replace_all(markdown, |c: &regex::Captures| {
            let alt = &c[1];
            if alt.trim().is_empty() {
                String::new()
            } else {
                format!("![{alt}]")
            }
        })
        .into_owned()
}

/// `<meta>` names whose front-matter line is worth its tokens.
const READER_META_NAMES: [&str; 4] = [
    "description",
    "author",
    "article:published_time",
    "article:modified_time",
];
const MAX_OMITTED_META_NAMES: usize = 25;

/// Drop the native converter's front-matter lines for `<meta>` tags outside `READER_META_NAMES`
/// (keys `meta-<name>`) and name them in one `meta_omitted` line. A page whose only content is
/// its `<head>` is returned whole.
pub fn prune_front_matter(markdown: &str) -> String {
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^(?:("(?:\\.|[^\\"])*")|([^"][^\n]*?)): "#).unwrap());
    if !markdown.starts_with("---\n") {
        return markdown.to_string();
    }
    let Some(end) = markdown[3..].find("\n---\n").map(|i| i + 3) else {
        return markdown.to_string();
    };
    let mut kept: Vec<&str> = Vec::new();
    let mut omitted: Vec<String> = Vec::new();
    for line in markdown[4..end].split('\n') {
        let Some(c) = KEY.captures(line) else {
            // No front matter: the body opens with a `---` rule.
            return markdown.to_string();
        };
        let name = match c.get(1) {
            Some(quoted) => match serde_json::from_str::<String>(quoted.as_str()) {
                Ok(n) => n,
                Err(_) => return markdown.to_string(),
            },
            None => c[2].to_string(),
        };
        match name.strip_prefix("meta-") {
            Some(meta) if !READER_META_NAMES.contains(&meta.to_lowercase().as_str()) => {
                omitted.push(meta.to_string());
            }
            _ => kept.push(line),
        }
    }
    if omitted.is_empty() {
        return markdown.to_string();
    }
    let rest = &markdown[end..];
    let head = kept.join("\n");
    let remaining = if head.is_empty() {
        rest[5..].to_string()
    } else {
        format!("---\n{head}{rest}")
    };
    if remaining.trim().chars().count() <= MIN_RENDERED_CHARS {
        return markdown.to_string();
    }
    let more = omitted.len().saturating_sub(MAX_OMITTED_META_NAMES);
    let shown = omitted[..omitted.len().min(MAX_OMITTED_META_NAMES)].join(", ");
    let note = format!(
        "{shown}{}; read the URL with :raw for their values",
        if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        }
    );
    // A JSON string is a YAML double-quoted scalar once YAML's extra line breaks are escaped.
    let value = serde_json::to_string(&note)
        .unwrap_or_default()
        .replace('\u{85}', "\\u0085")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let head = if head.is_empty() {
        String::new()
    } else {
        format!("{head}\n")
    };
    format!("---\n{head}meta_omitted: {value}{rest}")
}

/// True when most lines are short (menus, or a wrapper page around a linked document).
pub fn is_mostly_short_lines(content: &str) -> bool {
    let lines: Vec<&str> = content
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .collect();
    let short = lines
        .iter()
        .filter(|l| l.trim().chars().count() < 40)
        .count();
    lines.len() > 10 && short as f64 / lines.len() as f64 > 0.7
}

/// Whether the rendering looks JS-gated, or, for a lynx dump, mostly navigation. Reader backends
/// already drop navigation, so their short lines are content.
pub fn is_low_quality_output(content: &str, method: &str) -> bool {
    let lower = content.to_lowercase();
    if content.chars().count() < 1024 && JS_GATE_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    method == "lynx" && is_mostly_short_lines(content)
}

/// omp's native reader: `htmlToMarkdown(html, { cleanContent: true, hiddenContent: "reachable" })`.
fn native_markdown(html: &str) -> Option<String> {
    let options = ConversionOptions {
        preprocessing: PreprocessingOptions {
            enabled: true,
            remove_navigation: true,
            remove_forms: true,
            ..Default::default()
        },
        hidden_content: HiddenContent::Reachable,
        ..Default::default()
    };
    html_to_markdown_rs::convert(html, options)
        .ok()
        .and_then(|r| r.content)
}

async fn run_parallel(url: &str, budget: Duration, cx: &WebCx) -> Result<Option<String>, Aborted> {
    if find_parallel_api_key(&cx.env).await.is_none() {
        return Ok(None);
    }
    let options = ParallelExtractOptions {
        objective: Some("Extract the main content".into()),
        excerpts: Some(true),
        full_content: Some(false),
        ..Default::default()
    };
    let urls = [url.to_string()];
    let call = extract_with_parallel(&urls, &options, cx);
    match cancellable(&cx.cancel, tokio::time::timeout(budget, call)).await? {
        Ok(Ok(result)) => Ok(result.results.first().map(get_parallel_extract_content)),
        Ok(Err(SearchError::Aborted)) => Err(Aborted),
        Ok(Err(_)) | Err(_) => Ok(None),
    }
}

async fn run_firecrawl(url: &str, budget: Duration, cx: &WebCx) -> Result<Option<String>, Aborted> {
    if find_firecrawl_api_key(&cx.env).await.is_none() {
        return Ok(None);
    }
    let call = scrape_with_firecrawl(url, Some(budget), cx);
    match cancellable(&cx.cancel, tokio::time::timeout(budget, call)).await? {
        Ok(Ok(markdown)) => Ok(markdown),
        Ok(Err(SearchError::Aborted)) => Err(Aborted),
        Ok(Err(_)) | Err(_) => Ok(None),
    }
}

const JINA_MARKDOWN_MARKER: &str = "Markdown Content:";
const JINA_READER_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// The markdown after Jina's `Markdown Content:` marker; `None` when Jina reports its own fetch
/// failed, or the page is a loading/JS stub.
fn parse_jina_reader_content(body: &str) -> Option<String> {
    static TARGET_FAILED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^Warning: Target URL returned error").unwrap());
    let start = body.find(JINA_MARKDOWN_MARKER)?;
    if TARGET_FAILED.is_match(&body[..start]) {
        return None;
    }
    let content = body[start + JINA_MARKDOWN_MARKER.len()..].trim();
    if content.chars().count() < 100
        || content.starts_with("Loading...")
        || content.starts_with("Please enable JavaScript")
    {
        return None;
    }
    Some(content.to_string())
}

async fn run_jina(url: &str, budget: Duration, cx: &WebCx) -> Result<Option<String>, Aborted> {
    let api_key = cx.env.credential("jina").await;
    let mut req = client()
        .get(format!("https://r.jina.ai/{url}"))
        .header("Accept", "text/markdown")
        .header("X-No-Cache", "true")
        .timeout(budget);
    if let Some(key) = api_key {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    let work = async {
        let response = req.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        if response
            .content_length()
            .is_some_and(|n| n > JINA_READER_MAX_BYTES)
        {
            return None;
        }
        parse_jina_reader_content(&response.text().await.ok()?)
    };
    cancellable(&cx.cancel, work).await
}

/// Whether `cmd` is an executable on `PATH`.
fn has_command(cmd: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path)
        .any(|dir| std::fs::metadata(dir.join(cmd)).is_ok_and(|m| m.is_file() && is_executable(&m)))
}

#[cfg(unix)]
fn is_executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    true
}

/// Run a reader CLI until `deadline`; its stdout on exit status 0. None inside `guard::public_only`: the
/// CLI fetches the URL itself, past the guard.
async fn run_command(
    args: &[&str],
    deadline: tokio::time::Instant,
    cx: &WebCx,
) -> Result<Option<String>, Aborted> {
    if crate::web::guard::active()
        || !has_command(args[0])
        || tokio::time::Instant::now() >= deadline
    {
        return Ok(None);
    }
    let mut cmd = tokio::process::Command::new(args[0]);
    cmd.args(&args[1..])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let run = tokio::time::timeout_at(deadline, cmd.output());
    Ok(match cancellable(&cx.cancel, run).await? {
        Ok(Ok(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        _ => None,
    })
}

/// `providers` in the `providers.fetch` preference: `auto` (or a backend outside `providers`)
/// keeps the default order; any other backend goes first, the rest follow as fallbacks.
fn preferred_order(providers: &[FetchProvider], cx: &WebCx) -> Vec<FetchProvider> {
    let preference = cx
        .env
        .setting::<String>("providers.fetch")
        .and_then(|p| FetchProvider::parse(&p))
        .filter(|p| providers.contains(p));
    match preference {
        None => providers.to_vec(),
        Some(p) => std::iter::once(p)
            .chain(providers.iter().copied().filter(|m| *m != p))
            .collect(),
    }
}

pub struct HtmlRenderResult {
    pub content: String,
    pub ok: bool,
    pub method: String,
}

/// Render HTML to markdown through the reader backends (native, trafilatura, lynx, Parallel,
/// Firecrawl, Jina) in `providers` order, as reordered by `providers.fetch`. Each output must
/// clear the length and JS-gate checks (a lynx dump the navigation check too); a remote reader's
/// short copy of a block page is skipped. The highest-priority substantial output that fails the
/// gate is returned only when nothing clears it. `timeout` bounds the subprocess readers; remote
/// readers are each capped at 10s so a stall cannot starve later readers.
pub async fn render_html_to_text(
    url: &str,
    html: &str,
    timeout: f64,
    cx: &WebCx,
    providers: &[FetchProvider],
) -> Result<HtmlRenderResult, Aborted> {
    let budget = Duration::from_secs_f64(timeout.max(0.001));
    let deadline = tokio::time::Instant::now() + budget;
    let remote_budget = budget.min(REMOTE_READER_MAX);
    let mut low_quality: Option<(String, FetchProvider)> = None;
    for method in preferred_order(providers, cx) {
        if cx.cancel.is_cancelled() {
            return Err(Aborted);
        }
        let rendered = match method {
            FetchProvider::Native => {
                let html = html.to_string();
                cancellable(
                    &cx.cancel,
                    tokio::task::spawn_blocking(move || native_markdown(&html)),
                )
                .await?
                .ok()
                .flatten()
            }
            FetchProvider::Trafilatura => {
                run_command(
                    &["trafilatura", "-u", url, "--output-format", "markdown"],
                    deadline,
                    cx,
                )
                .await?
            }
            FetchProvider::Lynx => {
                run_command(
                    &["lynx", "-dump", "-nolist", "-width", "250", url],
                    deadline,
                    cx,
                )
                .await?
            }
            FetchProvider::Parallel => run_parallel(url, remote_budget, cx).await?,
            FetchProvider::Firecrawl => run_firecrawl(url, remote_budget, cx).await?,
            FetchProvider::Jina => run_jina(url, remote_budget, cx).await?,
        };
        let Some(rendered) = rendered.filter(|r| !r.is_empty()) else {
            continue;
        };
        let content = strip_data_uri_images(&rendered);
        if content.trim().chars().count() <= MIN_RENDERED_CHARS {
            continue;
        }
        if method.is_remote() && content.chars().count() <= BLOCK_PAGE_MAX_CHARS {
            let lower = content.to_lowercase();
            if BLOCK_PAGE_PHRASES
                .iter()
                .chain(JS_GATE_PHRASES.iter())
                .any(|p| lower.contains(p))
            {
                continue;
            }
        }
        if !is_low_quality_output(&content, method.as_str()) {
            return Ok(HtmlRenderResult {
                content,
                ok: true,
                method: method.as_str().into(),
            });
        }
        if low_quality.is_none() {
            low_quality = Some((content, method));
        }
    }
    Ok(match low_quality {
        Some((content, method)) => HtmlRenderResult {
            content,
            ok: true,
            method: method.as_str().into(),
        },
        None => HtmlRenderResult {
            content: String::new(),
            ok: false,
            method: "none".into(),
        },
    })
}

/// Links to convertible documents (PDF, DOCX, …) in the page, resolved, at most 20 (wrapper pages).
pub fn extract_document_links(html: &str, base_url: &str) -> Vec<String> {
    static ANCHOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<a\b[^>]*>").unwrap());
    let base = url::Url::parse(base_url).ok();
    let mut links: Vec<String> = Vec::new();
    let window = &html[..floor_char(html, 512 * 1024)];
    for m in ANCHOR.find_iter(window) {
        let Some(href) = get_html_attribute(m.as_str(), "href").filter(|h| !h.is_empty()) else {
            continue;
        };
        if !is_convertible_extension(&filename_extension_hint(&href)) {
            continue;
        }
        let resolved = if href.starts_with("http") {
            href
        } else {
            match base.as_ref().and_then(|b| b.join(&href).ok()) {
                Some(u) => u.to_string(),
                None => break,
            }
        };
        if links.contains(&resolved) {
            continue;
        }
        links.push(resolved);
        if links.len() >= 20 {
            break;
        }
    }
    links
}

/// Link targets a rendering kept, as written and resolved against the page.
pub fn rendered_link_targets(markdown: &str, base_url: &str) -> std::collections::HashSet<String> {
    static DEST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\]\(\s*(?:<([^>]*)>|([^)\s]+))").unwrap());
    let base = url::Url::parse(base_url).ok();
    let mut targets = std::collections::HashSet::new();
    for c in DEST.captures_iter(markdown) {
        let dest = c.get(1).or(c.get(2)).map_or("", |m| m.as_str());
        targets.insert(dest.to_string());
        if let Some(u) = base.as_ref().and_then(|b| b.join(dest).ok()) {
            targets.insert(u.to_string());
        }
    }
    targets
}

/// `JSON.stringify(JSON.parse(content), null, 2)`, or the input when it is not JSON.
pub fn format_json(content: &str) -> String {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| content.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llms_candidates() {
        assert_eq!(
            build_llm_endpoint_candidates("https://a.com/"),
            [
                "https://a.com/.well-known/llms.txt",
                "https://a.com/llms.txt",
                "https://a.com/llms.md"
            ]
        );
        assert_eq!(
            build_llm_endpoint_candidates("https://a.com/docs/x/page"),
            [
                "https://a.com/docs/x/llms.txt",
                "https://a.com/docs/x/llms.md",
                "https://a.com/docs/llms.txt",
                "https://a.com/docs/llms.md"
            ]
        );
    }

    #[test]
    fn data_uri_images() {
        assert_eq!(
            strip_data_uri_images("a ![logo](data:image/png;base64,AAA \"t\") b ![](data:x)"),
            "a ![logo] b "
        );
    }

    #[test]
    fn front_matter_pruned() {
        let body = "x".repeat(200);
        let md = format!("---\ntitle: T\nmeta-viewport: w\nmeta-description: d\n---\n\n{body}");
        let out = prune_front_matter(&md);
        assert_eq!(
            out,
            format!(
                "---\ntitle: T\nmeta-description: d\nmeta_omitted: \"viewport; read the URL with :raw for their values\"\n---\n\n{body}"
            )
        );
    }

    #[test]
    fn alternates() {
        let html = r#"<html><head><link rel="alternate" type="text/markdown" href="/docs/a.md"><link rel="alternate" type="application/rss+xml" href="/feed/"></head></html>"#;
        assert_eq!(
            parse_alternate_links(html, "https://x.com/docs/a"),
            [("/docs/a.md".to_string(), AlternateKind::Markdown)]
        );
    }
}
