//! `web_fetch` (omp `tools/fetch.ts`): render a URL to text through the site-specific scrapers,
//! binary handlers (documents, notebooks, SQLite, archives, images), content negotiation,
//! alternate representations and the reader backends, with omp's read selectors.

pub mod binary;
pub mod page;
pub mod reader;
pub mod selector;

use base64::Engine;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, MAX_BYTES, RenderResult, finalize_output, load_page, looks_like_html,
    mime_of, now_iso,
};
use crate::web::scrapers::HANDLERS;
use crate::web::scrapers::utils::{BinaryFetch, convert_with_markit, fetch_binary};
use binary::{
    ArchiveFormat, MAX_INLINE_IMAGE_OUTPUT_BYTES, MAX_INLINE_IMAGE_SOURCE_BYTES,
    SUPPORTED_INLINE_IMAGE_MIME_TYPES, URL_ARCHIVE_LIST_LIMIT, archive_format_hint,
    binary_content_type, build_binary_notice, format_dimension_note, get_extension_hint,
    is_archive_hint, is_convertible, is_convertible_extension, is_notebook_hint, is_sqlite_hint,
    list_archive_root, looks_like_sqlite, notebook_to_editable_text, render_sqlite_payload,
    resize_image, sample_looks_binary, should_skip_body_download,
    should_skip_body_download_or_generic, sniff_archive_format,
};
use reader::{
    AlternateKind, FETCH_PROVIDER_ORDER, REMOTE_FETCH_PROVIDERS, extract_document_links,
    format_json, is_low_quality_output, is_mostly_short_lines, parse_alternate_links,
    parse_feed_to_markdown, prune_front_matter, render_html_to_text, rendered_link_targets,
    try_content_negotiation, try_llm_endpoints,
};

/// Default page of a URL read, in lines.
pub const FETCH_DEFAULT_MAX_LINES: usize = 300;
/// Seconds a URL read may take (omp's `fetch` default timeout).
pub const FETCH_TIMEOUT_SECS: f64 = 30.0;

/// omp `formatBytes`.
pub fn format_bytes(bytes: usize) -> String {
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes}B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1}KB", b / 1024.0)
    } else if b < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1}MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.1}GB", b / (1024.0 * 1024.0 * 1024.0))
    }
}

/// An image returned inline beside the text.
#[derive(Clone, Debug)]
pub struct ImagePayload {
    /// base64
    pub data: String,
    pub mime_type: String,
}

/// A rendered URL, with the inline image when the URL is one.
#[derive(Clone, Debug)]
pub struct FetchRenderResult {
    pub result: RenderResult,
    pub image: Option<ImagePayload>,
}

impl From<RenderResult> for FetchRenderResult {
    fn from(result: RenderResult) -> Self {
        Self {
            result,
            image: None,
        }
    }
}

struct Ctx<'a> {
    url: &'a str,
    fetched_at: &'a str,
}

impl Ctx<'_> {
    fn result(
        &self,
        final_url: &str,
        content_type: &str,
        method: &str,
        content: String,
        truncated: bool,
        notes: Vec<String>,
    ) -> FetchRenderResult {
        RenderResult {
            url: self.url.to_string(),
            final_url: final_url.to_string(),
            content_type: content_type.to_string(),
            method: method.to_string(),
            content,
            fetched_at: self.fetched_at.to_string(),
            truncated,
            notes,
        }
        .into()
    }

    /// A binary-payload result: `finalize_output`'d content under the binary content type.
    fn binary(
        &self,
        final_url: &str,
        mime: &str,
        method: &str,
        content: &str,
        notes: Vec<String>,
    ) -> FetchRenderResult {
        self.result(
            final_url,
            &binary_content_type(mime),
            method,
            finalize_output(content),
            false,
            notes,
        )
    }
}

/// First site-specific handler that renders the URL (omp `handleSpecialUrls`).
async fn handle_special_urls(
    url: &str,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<RenderResult>, Aborted> {
    for handler in HANDLERS {
        if cx.cancel.is_cancelled() {
            return Err(Aborted);
        }
        if let Some(result) = handler(url, timeout, cx).await? {
            return Ok(Some(result));
        }
    }
    Ok(None)
}

enum BinaryPayload {
    Result(FetchRenderResult),
    /// The re-fetched bytes are text after all; render them instead of the first response.
    Text(String),
}

/// Render a payload that is binary by type hint or by content: notebook cells, SQLite tables,
/// an archive's root listing, else a binary notice (omp `tryRenderBinaryPayload`).
#[allow(clippy::too_many_arguments)]
async fn try_render_binary_payload(
    c: &Ctx<'_>,
    final_url: &str,
    mime: &str,
    ext_hint: &str,
    raw_content: &str,
    body_skipped: bool,
    timeout: f64,
    cx: &WebCx,
    notes: &[String],
    prefetched: Option<Result<BinaryFetch, String>>,
) -> Result<Option<BinaryPayload>, Aborted> {
    let has_notebook_hint = is_notebook_hint(mime, ext_hint);
    let has_sqlite_hint = is_sqlite_hint(mime, ext_hint);
    let has_archive_hint = is_archive_hint(mime, ext_hint);
    let raw_looks_binary = body_skipped || sample_looks_binary(raw_content);
    if !has_notebook_hint && !has_sqlite_hint && !has_archive_hint && !raw_looks_binary {
        return Ok(None);
    }
    let mut notes = notes.to_vec();
    let was_prefetched = prefetched.is_some();
    let binary = match prefetched {
        Some(b) => b,
        None => fetch_binary(final_url, timeout, &cx.cancel).await?,
    };
    let binary = match binary {
        Ok(b) => b,
        Err(e) => {
            // A prefetched failure was already noted by the conversion step.
            if !was_prefetched {
                notes.push(format!("Binary fetch failed: {e}"));
            }
            let notice = build_binary_notice(final_url, mime, None);
            return Ok(Some(BinaryPayload::Result(
                c.binary(final_url, mime, "binary", &notice, notes),
            )));
        }
    };
    let bytes = binary.bytes;
    let size = Some(bytes.len());
    let failed = |notes: Vec<String>| {
        BinaryPayload::Result(c.binary(
            final_url,
            mime,
            "binary",
            &build_binary_notice(final_url, mime, size),
            notes,
        ))
    };
    let binary_ext = Some(get_extension_hint(
        final_url,
        binary.content_disposition.as_deref(),
    ))
    .filter(|e| !e.is_empty())
    .unwrap_or_else(|| ext_hint.to_string());

    if is_notebook_hint(mime, &binary_ext) {
        let text = String::from_utf8_lossy(&bytes);
        return Ok(Some(match notebook_to_editable_text(&text, final_url) {
            Ok(rendered) => {
                BinaryPayload::Result(c.binary(final_url, mime, "notebook", &rendered, notes))
            }
            Err(e) => {
                notes.push(format!("Notebook rendering failed: {e}"));
                failed(notes)
            }
        }));
    }

    if is_sqlite_hint(mime, &binary_ext) || looks_like_sqlite(&bytes) {
        let owned = bytes.clone();
        let rendered = tokio::task::spawn_blocking(move || render_sqlite_payload(&owned));
        let rendered = crate::web::http::cancellable(&cx.cancel, rendered)
            .await?
            .unwrap_or_else(|e| Err(e.to_string()));
        return Ok(Some(match rendered {
            Ok(list) => BinaryPayload::Result(c.binary(final_url, mime, "sqlite", &list, notes)),
            Err(e) => {
                notes.push(format!("SQLite rendering failed: {e}"));
                failed(notes)
            }
        }));
    }

    let hinted = archive_format_hint(mime, &binary_ext);
    let should_sniff = hinted.is_some() || !is_convertible(mime, &binary_ext);
    let archive: Option<ArchiveFormat> =
        hinted.or_else(|| should_sniff.then(|| sniff_archive_format(&bytes)).flatten());
    if let Some(format) = archive {
        return Ok(Some(
            match list_archive_root(&bytes, format, URL_ARCHIVE_LIST_LIMIT) {
                Ok(list) => {
                    BinaryPayload::Result(c.binary(final_url, mime, "archive", &list, notes))
                }
                Err(e) => {
                    notes.push(format!("Archive rendering failed: {e}"));
                    failed(notes)
                }
            },
        ));
    }

    if raw_looks_binary
        && !body_skipped
        && !has_notebook_hint
        && !has_sqlite_hint
        && !has_archive_hint
    {
        let content_type = binary.content_type.as_deref().unwrap_or(mime);
        let head = &bytes[..bytes.len().min(4096)];
        if !sample_looks_binary(&crate::web::http::decode_body(head, content_type)) {
            // The refetch may have negotiated a different encoding; render its text.
            return Ok(Some(BinaryPayload::Text(crate::web::http::decode_body(
                &bytes,
                content_type,
            ))));
        }
    }

    if raw_looks_binary {
        return Ok(Some(failed(notes)));
    }
    Ok(None)
}

/// The fetch pipeline (omp `renderUrl`).
pub async fn render_url(
    url: &str,
    timeout: f64,
    raw: bool,
    cx: &WebCx,
) -> Result<FetchRenderResult, Aborted> {
    let mut notes: Vec<String> = Vec::new();
    let fetched_at = now_iso();
    if cx.cancel.is_cancelled() {
        return Err(Aborted);
    }
    if url.starts_with("pi-internal://") {
        return Ok(Ctx {
            url,
            fetched_at: &fetched_at,
        }
        .result(
            url,
            "text/plain",
            "internal",
            String::new(),
            false,
            vec!["Internal protocol URL - no external content".into()],
        ));
    }
    let url = selector::normalize_url(url);
    let url = url.as_str();
    let c = Ctx {
        url,
        fetched_at: &fetched_at,
    };

    // Step 1: site-specific handlers (unless raw mode).
    if !raw && let Some(special) = handle_special_urls(url, timeout, cx).await? {
        return Ok(special.into());
    }

    // Step 2: fetch the page. Generic-MIME responses for convertible extensions are re-fetched
    // as bytes below, so their first body read is skipped.
    let request_ext = get_extension_hint(url, None);
    let skip: fn(&str) -> bool = if is_convertible_extension(&request_ext) {
        should_skip_body_download_or_generic
    } else {
        should_skip_body_download
    };
    let opts = LoadPageOptions {
        skip_body_for_content_type: Some(skip),
        ..LoadPageOptions::timeout(timeout)
    };
    let mut response = load_page(url, &opts, &cx.cancel).await?;
    if response.ok
        && response.body_skipped
        && !should_skip_body_download(&response.content_type)
        && !is_convertible_extension(&get_extension_hint(&response.final_url, None))
    {
        // A redirect dropped the convertible extension; the body is needed after all.
        let opts = LoadPageOptions {
            skip_body_for_content_type: Some(should_skip_body_download),
            ..LoadPageOptions::timeout(timeout)
        };
        response = load_page(url, &opts, &cx.cancel).await?;
    }
    if cx.cancel.is_cancelled() {
        return Err(Aborted);
    }

    // A wall's response is never ok; one served with a 2xx status is a challenge interstitial.
    let challenge = response.blocked_by.is_some() && response.status.is_some_and(|s| s < 300);
    if challenge && !raw {
        // The challenge page is not the content: only a reader fetching from elsewhere can get it.
        let wall = format!(
            "bot protection ({}, HTTP {})",
            response.blocked_by.as_deref().unwrap_or(""),
            response.status.unwrap_or(0)
        );
        let remote = render_html_to_text(
            &response.final_url,
            &response.content,
            timeout,
            cx,
            &REMOTE_FETCH_PROVIDERS,
        )
        .await?;
        let mime = mime_of(&response.content_type);
        if remote.ok && !is_low_quality_output(&remote.content, &remote.method) {
            return Ok(c.result(
                &response.final_url,
                &mime,
                &remote.method,
                finalize_output(&remote.content),
                false,
                vec![format!(
                    "Direct fetch was stopped by {wall}; read through {}",
                    remote.method
                )],
            ));
        }
        return Ok(c.result(
            &response.final_url,
            &mime,
            "blocked",
            String::new(),
            false,
            vec![format!(
                "Blocked by {wall}: the site served a challenge instead of the page, and no reader backend got past it; a browser that runs the page's JavaScript like Chrome may get through"
            )],
        ));
    }
    // `:raw` returns a challenge page as fetched.
    if !response.ok && !(challenge && raw) {
        let mut notes = vec![match response.status {
            Some(s) => format!("Failed to fetch URL (HTTP {s})"),
            None => "Failed to fetch URL".into(),
        }];
        if let Some(b) = &response.blocked_by {
            notes.push(format!("Blocked by bot protection ({b})"));
        }
        if let Some(e) = &response.error {
            notes.push(format!("Cause: {e}"));
        }
        let final_url = if response.final_url.is_empty() {
            url
        } else {
            &response.final_url
        };
        let ct = if response.content_type.is_empty() {
            "unknown"
        } else {
            &response.content_type
        };
        return Ok(c.result(final_url, ct, "failed", String::new(), false, notes));
    }
    if response.status == Some(204) {
        let ct = if response.content_type.is_empty() {
            "unknown"
        } else {
            &response.content_type
        };
        return Ok(c.result(
            &response.final_url,
            ct,
            "no-content",
            String::new(),
            false,
            vec!["HTTP 204 No Content".into()],
        ));
    }

    let final_url = response.final_url.clone();
    let final_url = final_url.as_str();
    let mut raw_content = std::mem::take(&mut response.content);
    let truncated = response.truncated;
    let mime = mime_of(&response.content_type);
    let ext_hint = get_extension_hint(final_url, None);

    // Images: inline, resized to the output budget.
    let mut skip_convertible_retry = false;
    if let Some(image_mime) = binary::resolve_image_mime_type(&mime, &ext_hint) {
        if !SUPPORTED_INLINE_IMAGE_MIME_TYPES.contains(&image_mime.as_str()) {
            notes.push(format!(
                "Image MIME type {image_mime} is unsupported for inline model serialization; returning text metadata only"
            ));
            notes.push("Falling back to textual rendering from initial response".into());
            skip_convertible_retry = true;
        } else {
            match fetch_binary(final_url, timeout, &cx.cancel).await? {
                Ok(bin) => {
                    notes.push("Fetched image binary".into());
                    let too_large = |notes: Vec<String>| {
                        c.result(
                            final_url,
                            &image_mime,
                            "image-too-large",
                            finalize_output(&format!(
                                "Fetched image content ({image_mime}), but it is too large to inline render."
                            )),
                            false,
                            notes,
                        )
                    };
                    if bin.bytes.len() > MAX_INLINE_IMAGE_SOURCE_BYTES {
                        notes.push(format!(
                            "Image exceeds inline source limit ({} bytes > {MAX_INLINE_IMAGE_SOURCE_BYTES} bytes)",
                            bin.bytes.len()
                        ));
                        return Ok(too_large(notes));
                    }
                    let bytes = bin.bytes;
                    let resized = crate::web::http::cancellable(
                        &cx.cancel,
                        tokio::task::spawn_blocking(move || {
                            resize_image(&bytes, MAX_INLINE_IMAGE_OUTPUT_BYTES)
                        }),
                    )
                    .await?
                    .ok()
                    .flatten();
                    let Some(resized) = resized else {
                        notes.push(format!(
                            "Fetched payload could not be decoded as {image_mime}; returning text metadata only"
                        ));
                        return Ok(c.result(
                            final_url,
                            &image_mime,
                            "image-invalid",
                            finalize_output(&raw_content),
                            truncated,
                            notes,
                        ));
                    };
                    if resized.buffer.len() > MAX_INLINE_IMAGE_OUTPUT_BYTES {
                        notes.push(format!(
                            "Image exceeds inline output limit after resize ({} bytes > {MAX_INLINE_IMAGE_OUTPUT_BYTES} bytes)",
                            resized.buffer.len()
                        ));
                        return Ok(too_large(notes));
                    }
                    let mut summary = format!("Fetched image content ({}).", resized.mime_type);
                    if let Some(note) = format_dimension_note(&resized) {
                        summary.push('\n');
                        summary.push_str(&note);
                    }
                    let mut out = c.result(
                        final_url,
                        &resized.mime_type,
                        "image",
                        finalize_output(&summary),
                        false,
                        notes,
                    );
                    out.image = Some(ImagePayload {
                        data: base64::engine::general_purpose::STANDARD.encode(&resized.buffer),
                        mime_type: resized.mime_type,
                    });
                    return Ok(out);
                }
                Err(e) => {
                    notes.push(format!("Binary fetch failed: {e}"));
                    notes.push("Falling back to textual rendering from initial response".into());
                    skip_convertible_retry = true;
                }
            }
        }
    }

    // Step 3: convertible documents (PDF, DOCX, …).
    let mut convertible_binary: Option<Result<BinaryFetch, String>> = None;
    if !skip_convertible_retry && is_convertible(&mime, &ext_hint) {
        let fetched = fetch_binary(final_url, timeout, &cx.cancel).await?;
        match &fetched {
            Ok(bin) => {
                let ext = Some(get_extension_hint(
                    final_url,
                    bin.content_disposition.as_deref(),
                ))
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| ext_hint.clone());
                let converted = convert_with_markit(&bin.bytes, &ext, timeout, &cx.cancel).await?;
                if converted.ok {
                    if converted.content.trim().chars().count() > 50 {
                        notes.push("Converted with markit".into());
                        return Ok(c.result(
                            final_url,
                            &mime,
                            "markit",
                            finalize_output(&converted.content),
                            false,
                            notes,
                        ));
                    }
                    notes.push("markit conversion produced no usable output".into());
                } else if let Some(e) = &converted.error {
                    notes.push(format!("markit conversion failed: {e}"));
                } else {
                    notes.push("markit conversion failed".into());
                }
            }
            Err(e) => notes.push(format!("Binary fetch failed: {e}")),
        }
        convertible_binary = Some(fetched);
    }

    match try_render_binary_payload(
        &c,
        final_url,
        &mime,
        &ext_hint,
        &raw_content,
        response.body_skipped,
        timeout,
        cx,
        &notes,
        convertible_binary,
    )
    .await?
    {
        Some(BinaryPayload::Result(r)) => return Ok(r),
        Some(BinaryPayload::Text(text)) => raw_content = text,
        None => {}
    }
    let raw_content = raw_content.as_str();

    // Step 4: non-HTML text.
    let is_html = mime.contains("html") || mime.contains("xhtml");
    let is_json = mime.contains("json");
    let is_xml = mime.contains("xml") && !is_html;
    let is_text = mime.contains("text/plain") || mime.contains("text/markdown");
    let is_feed = mime.contains("rss") || mime.contains("atom") || mime.contains("feed");

    // Raw mode returns the body verbatim, skipping every text-shaping branch below.
    if raw {
        return Ok(c.result(
            final_url,
            &mime,
            "raw",
            raw_content.to_string(),
            truncated,
            notes,
        ));
    }
    if is_json {
        return Ok(c.result(
            final_url,
            &mime,
            "json",
            finalize_output(&format_json(raw_content)),
            truncated,
            notes,
        ));
    }
    if is_feed || (is_xml && (raw_content.contains("<rss") || raw_content.contains("<feed"))) {
        return Ok(c.result(
            final_url,
            &mime,
            "feed",
            finalize_output(&parse_feed_to_markdown(raw_content, 10)),
            truncated,
            notes,
        ));
    }
    if is_text && !looks_like_html(raw_content) {
        return Ok(c.result(
            final_url,
            &mime,
            "text",
            finalize_output(raw_content),
            truncated,
            notes,
        ));
    }

    // Step 5: HTML — digestible representations first, then the reader backends.
    if is_html {
        let alternates = parse_alternate_links(raw_content, final_url);
        let base = url::Url::parse(final_url).ok();
        let resolve = |href: &str| {
            base.as_ref()
                .and_then(|b| b.join(href).ok())
                .map_or_else(|| href.to_string(), |u| u.to_string())
        };

        // 5A: page-specific markdown alternate.
        if let Some((href, _)) = alternates
            .iter()
            .find(|(_, k)| *k == AlternateKind::Markdown)
        {
            let resolved = resolve(href);
            let alt = load_page(&resolved, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
            if alt.ok && alt.content.trim().len() > 100 && !looks_like_html(&alt.content) {
                notes.push(format!("Used markdown alternate: {resolved}"));
                return Ok(c.result(
                    &alt.final_url,
                    "text/markdown",
                    "alternate-markdown",
                    finalize_output(&alt.content),
                    alt.truncated,
                    notes,
                ));
            }
        }

        // 5B: content negotiation.
        if let Some(neg) = try_content_negotiation(url, timeout, cx).await? {
            notes.push(format!("Content negotiation returned {}", neg.content_type));
            return Ok(c.result(
                &neg.final_url,
                &mime_of(&neg.content_type),
                "content-negotiation",
                finalize_output(&neg.content),
                neg.truncated,
                notes,
            ));
        }

        // 5C: feed alternates.
        for (href, _) in alternates
            .iter()
            .filter(|(_, k)| *k == AlternateKind::Feed)
            .take(2)
        {
            let resolved = resolve(href);
            let alt = load_page(&resolved, &LoadPageOptions::timeout(timeout), &cx.cancel).await?;
            if alt.ok && alt.content.trim().len() > 200 {
                notes.push(format!("Used feed alternate: {resolved}"));
                return Ok(c.result(
                    &alt.final_url,
                    "application/feed",
                    "alternate-feed",
                    finalize_output(&parse_feed_to_markdown(&alt.content, 10)),
                    alt.truncated,
                    notes,
                ));
            }
        }

        if cx.cancel.is_cancelled() {
            return Err(Aborted);
        }

        // 5D: the reader-backend chain.
        let html =
            render_html_to_text(final_url, raw_content, timeout, cx, &FETCH_PROVIDER_ORDER).await?;
        if !html.ok {
            notes.push("html rendering failed (no reader backend produced usable output)".into());
            if let Some(llm) = try_llm_endpoints(final_url, timeout, cx).await? {
                notes.push(format!("Used llms.txt fallback: {}", llm.endpoint));
                return Ok(c.result(
                    &llm.final_url,
                    "text/plain",
                    "llms.txt",
                    finalize_output(&llm.content),
                    llm.truncated,
                    notes,
                ));
            }
            return Ok(c.result(
                final_url,
                &mime,
                "raw-html",
                finalize_output(raw_content),
                truncated,
                notes,
            ));
        }

        // Step 6: a low-quality rendering, or a short-line one under a page (a wrapper around a
        // PDF/DOCX whose link the reader kept), has its document tried.
        let low_quality = is_low_quality_output(&html.content, &html.method);
        let wrapper_shaped = !low_quality
            && is_mostly_short_lines(&html.content)
            && html.content.split('\n').count() <= FETCH_DEFAULT_MAX_LINES;
        let mut doc_links = if low_quality || wrapper_shaped {
            extract_document_links(raw_content, final_url)
        } else {
            Vec::new()
        };
        if wrapper_shaped {
            let rendered = rendered_link_targets(&html.content, final_url);
            doc_links.retain(|l| rendered.contains(l));
        }
        if let Some(doc_url) = doc_links.first() {
            match fetch_binary(doc_url, timeout, &cx.cancel).await? {
                Ok(bin) => {
                    let ext = get_extension_hint(doc_url, bin.content_disposition.as_deref());
                    let converted =
                        convert_with_markit(&bin.bytes, &ext, timeout, &cx.cancel).await?;
                    if converted.ok
                        && converted.content.trim().chars().count() > html.content.chars().count()
                    {
                        notes.push(format!("Extracted and converted document: {doc_url}"));
                        return Ok(c.result(
                            final_url,
                            "application/document",
                            "extracted-document",
                            finalize_output(&converted.content),
                            false,
                            notes,
                        ));
                    }
                    if !converted.ok
                        && let Some(e) = &converted.error
                    {
                        notes.push(format!("markit conversion failed: {e}"));
                    }
                }
                Err(e) => notes.push(format!("Binary fetch failed: {e}")),
            }
        }

        if low_quality {
            if let Some(llm) = try_llm_endpoints(final_url, timeout, cx).await? {
                notes.push(format!("Used llms.txt fallback: {}", llm.endpoint));
                return Ok(c.result(
                    final_url,
                    "text/plain",
                    "llms.txt",
                    finalize_output(&llm.content),
                    llm.truncated,
                    notes,
                ));
            }
            notes.push("Page appears to require JavaScript or is mostly navigation".into());
        }

        // Every check above judged the rendering whole; only the copy returned is pruned.
        let content = if html.method == "native" {
            prune_front_matter(&html.content)
        } else {
            html.content
        };
        return Ok(c.result(
            final_url,
            &mime,
            &html.method,
            finalize_output(&content),
            truncated,
            notes,
        ));
    }

    Ok(c.result(
        final_url,
        &mime,
        "raw",
        finalize_output(raw_content),
        truncated,
        notes,
    ))
}

/// A rendered URL: the read output (header + body, or the bare body in raw mode) and the body.
pub struct ReadUrlEntry {
    pub result: RenderResult,
    pub image: Option<ImagePayload>,
    pub output: String,
    pub content: String,
}

/// Header block + body (omp `buildUrlReadOutput`); raw mode returns the body alone.
pub fn build_url_read_output(result: &RenderResult, content: &str, raw: bool) -> String {
    if raw {
        return content.to_string();
    }
    let mut output = format!(
        "URL: {}\nContent-Type: {}\nMethod: {}\n",
        result.final_url, result.content_type, result.method
    );
    if !result.notes.is_empty() {
        output.push_str(&format!("Notes: {}\n", result.notes.join("; ")));
    }
    output.push_str("\n---\n\n");
    output.push_str(content);
    output
}

/// Fetch and render a URL for a read (omp `fetchReadUrl`).
pub async fn fetch_read_url(url: &str, raw: bool, cx: &WebCx) -> Result<ReadUrlEntry, Aborted> {
    let FetchRenderResult { mut result, image } =
        render_url(url, FETCH_TIMEOUT_SECS, raw, cx).await?;
    if result.truncated {
        // Covers special handlers and every pipeline branch, whichever response supplied the content.
        result.notes.push(format!(
            "Response body exceeded {} and was cut mid-stream; content is incomplete",
            format_bytes(MAX_BYTES)
        ));
    }
    let output = build_url_read_output(&result, &result.content, raw);
    let content = result.content.clone();
    Ok(ReadUrlEntry {
        result,
        image,
        output,
        content,
    })
}
