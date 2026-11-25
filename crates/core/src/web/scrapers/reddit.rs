//! Reddit reader for posts, comment threads, subreddit listings and user pages
//! (omp `web/scrapers/reddit.ts`).
//!
//! Reddit refuses its JSON API to many networks ("blocked by network security"), so a read tries
//! three sources in order and renders the first that answers:
//! 1. Reddit's JSON API: live and authoritative.
//! 2. A Redlib mirror: live HTML of the same path, scraped.
//! 3. The Arctic Shift archive: Reddit-shaped JSON; scores and the newest comments may lag.

use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};
use serde_json::Value;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, LoadPageOptions, RenderResult, ResultOpts, build_result, format_iso_date_ms,
    html_to_basic_markdown, load_page, now_iso, try_parse_json,
};

const REDDIT_ORIGIN: &str = "https://www.reddit.com";
/// Serves non-browser user agents; most public Redlib instances answer with an Anubis challenge or 429.
const REDLIB_HOST: &str = "safereddit.com";
const ARCTIC_SHIFT_API: &str = "https://arctic-shift.photon-reddit.com/api";
/// Archive comments per thread; past it the archive collapses replies into "more" stubs.
const ARCHIVE_COMMENT_LIMIT: usize = 500;
const ARCHIVE_LISTING_LIMIT: usize = 25;

static SUBREDDIT_SORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(hot|new|top|rising|controversial|best)$").unwrap());
static USER_TAB: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(overview|submitted|comments)$").unwrap());
static THING_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9]+$").unwrap());

const API_NOTE: &str = "Fetched via Reddit JSON API";
const ARCHIVE_NOTE: &str = "Fetched from the Arctic Shift archive (Reddit and Redlib unavailable): scores and the newest comments may lag, listings are newest-first";

/// What a Reddit URL points at; `path` is the canonical path every source requests.
#[derive(Default)]
struct Target {
    /// Path without trailing slash; empty for the front page.
    path: String,
    search: String,
    post_id: Option<String>,
    comment_id: Option<String>,
    subreddit: Option<String>,
    user: Option<String>,
    user_tab: Option<String>,
}

#[derive(Default)]
struct Post {
    title: String,
    author: String,
    subreddit: String,
    permalink: String,
    /// Markdown.
    body: String,
    score: Option<f64>,
    comments: Option<f64>,
    /// Epoch milliseconds.
    created: Option<f64>,
    /// Target of a link post.
    link: Option<String>,
    flair: Option<String>,
}

#[derive(Default)]
struct CommentContext {
    post_title: Option<String>,
    subreddit: Option<String>,
    permalink: Option<String>,
}

#[derive(Default)]
struct Comment {
    author: String,
    /// Markdown.
    body: String,
    score: Option<f64>,
    /// Epoch milliseconds.
    created: Option<f64>,
    is_op: bool,
    replies: Vec<Comment>,
    /// Replies the source collapsed instead of returning.
    hidden: f64,
    /// Thread a comment listed outside it (user pages) belongs to.
    context: Option<CommentContext>,
}

enum Entry {
    Post(Post),
    Comment(Comment),
}

enum Page {
    Thread {
        post: Box<Post>,
        comments: Vec<Comment>,
        hidden: f64,
    },
    Listing(Vec<Entry>),
}

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(run(url, timeout, cx))
}

fn parse_target(url: &url::Url) -> Option<Target> {
    static RAW_DOC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\.(json|rss|xml)$").unwrap());
    let host = url.host_str()?.to_lowercase();
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let search = url
        .query()
        .filter(|q| !q.is_empty())
        .map(|q| format!("?{q}"))
        .unwrap_or_default();

    if host == "redd.it" {
        if segments.len() != 1 || !THING_ID.is_match(segments[0]) {
            return None;
        }
        let id = segments[0].to_string();
        return Some(Target {
            path: format!("/comments/{id}"),
            post_id: Some(id),
            ..Default::default()
        });
    }
    if host != "reddit.com" && !host.ends_with(".reddit.com") {
        return None;
    }
    // An explicit `.json`/`.rss` URL asks for the raw document, not a rendering.
    if segments.iter().any(|s| RAW_DOC.is_match(s)) {
        return None;
    }
    let lower: Vec<String> = segments.iter().map(|s| s.to_lowercase()).collect();
    let first = lower.first().map(String::as_str);
    let owner = if matches!(first, Some("r" | "u" | "user")) {
        2
    } else {
        0
    };
    let subreddit = (first == Some("r"))
        .then(|| segments.get(1).map(|s| s.to_string()))
        .flatten();

    // /comments/<id>, /r/<sub>/comments/<id>/<slug>/<comment>, /user/<name>/comments/<id>/<slug>
    let post_id = (lower.get(owner).map(String::as_str) == Some("comments"))
        .then(|| segments.get(owner + 1))
        .flatten()
        .filter(|id| THING_ID.is_match(id));
    if let Some(post_id) = post_id {
        let focus = segments
            .get(owner + 3)
            .filter(|c| THING_ID.is_match(c))
            .map(|c| c.to_string());
        let prefix = subreddit
            .as_ref()
            .map(|s| format!("/r/{s}"))
            .unwrap_or_default();
        let focus_path = focus
            .as_ref()
            .map(|f| format!("/_/{f}"))
            .unwrap_or_default();
        return Some(Target {
            path: format!("{prefix}/comments/{post_id}{focus_path}"),
            post_id: Some(post_id.to_string()),
            comment_id: focus,
            subreddit,
            ..Default::default()
        });
    }

    let path = if segments.is_empty() {
        String::new()
    } else {
        format!("/{}", segments.join("/"))
    };
    if subreddit.is_some()
        && (segments.len() == 2 || (segments.len() == 3 && SUBREDDIT_SORT.is_match(&lower[2])))
    {
        return Some(Target {
            path,
            search,
            subreddit,
            ..Default::default()
        });
    }
    if owner == 2 && first != Some("r") && segments.len() >= 2 && segments.len() <= 3 {
        let tab = lower.get(2).cloned();
        if tab.as_ref().is_some_and(|t| !USER_TAB.is_match(t)) {
            return Some(Target {
                path,
                search,
                ..Default::default()
            });
        }
        return Some(Target {
            path: format!("/user/{}", segments[1..].join("/")),
            search,
            user: Some(segments[1].to_string()),
            user_tab: tab,
            ..Default::default()
        });
    }
    Some(Target {
        path,
        search,
        ..Default::default()
    })
}

fn absolute_url(href: Option<&str>) -> String {
    match href {
        None | Some("") => String::new(),
        Some(h) if h.starts_with('/') => format!("{REDDIT_ORIGIN}{h}"),
        Some(h) => h.to_string(),
    }
}

fn opt_str(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

/// `created_utc && created_utc * 1000`.
fn created_ms(data: &Value) -> Option<f64> {
    data["created_utc"]
        .as_f64()
        .map(|c| if c == 0.0 { 0.0 } else { c * 1000.0 })
}

fn post_from_data(data: &Value) -> Option<Post> {
    let title = data["title"].as_str().filter(|t| !t.is_empty())?;
    let permalink = absolute_url(data["permalink"].as_str());
    let link = (data["is_self"].as_bool() == Some(false))
        .then(|| data["url"].as_str())
        .flatten()
        .filter(|u| !u.is_empty() && *u != permalink)
        .map(str::to_string);
    Some(Post {
        title: title.to_string(),
        author: opt_str(&data["author"]).unwrap_or_else(|| "[deleted]".into()),
        subreddit: opt_str(&data["subreddit"]).unwrap_or_default(),
        permalink,
        body: opt_str(&data["selftext"]).unwrap_or_default(),
        score: data["score"].as_f64(),
        comments: data["num_comments"].as_f64(),
        created: created_ms(data),
        link,
        flair: opt_str(&data["link_flair_text"]),
    })
}

fn comment_from_data(data: &Value) -> Comment {
    let (replies, hidden) = match data["replies"]["data"]["children"].as_array() {
        Some(children) => comments_from_things(children),
        None => (Vec::new(), 0.0),
    };
    Comment {
        author: opt_str(&data["author"]).unwrap_or_else(|| "[deleted]".into()),
        body: opt_str(&data["body"]).unwrap_or_default(),
        score: data["score"].as_f64(),
        created: created_ms(data),
        is_op: data["is_submitter"].as_bool() == Some(true),
        replies,
        hidden,
        context: None,
    }
}

fn comments_from_things(things: &[Value]) -> (Vec<Comment>, f64) {
    let mut comments = Vec::new();
    let mut hidden = 0.0;
    for thing in things {
        match thing["kind"].as_str() {
            Some("t1") => comments.push(comment_from_data(&thing["data"])),
            Some("more") => {
                let data = &thing["data"];
                hidden += data["count"]
                    .as_f64()
                    .filter(|c| *c != 0.0)
                    .or_else(|| {
                        data["children"]
                            .as_array()
                            .map(|c| c.len() as f64)
                            .filter(|c| *c != 0.0)
                    })
                    .unwrap_or(0.0);
            }
            _ => {}
        }
    }
    (comments, hidden)
}

fn thread_from_things(post_data: Option<&Value>, comment_things: &[Value]) -> Option<Page> {
    let post = post_data.and_then(post_from_data)?;
    let (comments, hidden) = comments_from_things(comment_things);
    Some(Page::Thread {
        post: Box::new(post),
        comments,
        hidden,
    })
}

/// `things` as `(kind, data)` pairs.
fn listing_from_things<'v>(things: impl Iterator<Item = (&'v str, &'v Value)>) -> Option<Page> {
    let mut entries = Vec::new();
    for (kind, data) in things {
        match kind {
            "t3" => {
                if let Some(post) = post_from_data(data) {
                    entries.push(Entry::Post(post));
                }
            }
            "t1" => {
                let mut comment = comment_from_data(data);
                comment.context = Some(CommentContext {
                    post_title: opt_str(&data["link_title"]),
                    subreddit: opt_str(&data["subreddit"]),
                    permalink: Some(absolute_url(data["permalink"].as_str())),
                });
                entries.push(Entry::Comment(comment));
            }
            _ => {}
        }
    }
    (!entries.is_empty()).then_some(Page::Listing(entries))
}

fn json_opts(timeout: f64) -> LoadPageOptions {
    LoadPageOptions::timeout(timeout).header("Accept", "application/json")
}

// ---------------------------------------------------------------------------
// Reddit JSON API
// ---------------------------------------------------------------------------

async fn read_reddit_api(
    target: &Target,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<Page>, Aborted> {
    // URLSearchParams(search).set("raw_json", "1")
    let query = target.search.strip_prefix('?').unwrap_or(&target.search);
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    match pairs.iter().position(|(k, _)| k == "raw_json") {
        Some(i) => {
            pairs[i].1 = "1".into();
            let mut seen = false;
            pairs.retain(|(k, _)| {
                if k != "raw_json" {
                    return true;
                }
                let keep = !seen;
                seen = true;
                keep
            });
        }
        None => pairs.push(("raw_json".into(), "1".into())),
    }
    let params = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(&pairs)
        .finish();
    let result = load_page(
        &format!("{REDDIT_ORIGIN}{}/.json?{params}", target.path),
        &json_opts(timeout),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    let Some(data) = try_parse_json::<Value>(&result.content) else {
        return Ok(None);
    };
    if let Value::Array(listings) = &data {
        let post = listings
            .first()
            .and_then(|l| l["data"]["children"].get(0))
            .map(|t| &t["data"])
            .filter(|d| !d.is_null());
        let comments: &[Value] = listings
            .get(1)
            .and_then(|l| l["data"]["children"].as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        return Ok(thread_from_things(post, comments));
    }
    Ok(data["data"]["children"].as_array().and_then(|children| {
        listing_from_things(
            children
                .iter()
                .map(|t| (t["kind"].as_str().unwrap_or(""), &t["data"])),
        )
    }))
}

// ---------------------------------------------------------------------------
// Arctic Shift archive
// ---------------------------------------------------------------------------

async fn archive(query: &str, timeout: f64, cx: &WebCx) -> Result<Option<Value>, Aborted> {
    let result = load_page(
        &format!("{ARCTIC_SHIFT_API}/{query}"),
        &json_opts(timeout),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    Ok(try_parse_json::<Value>(&result.content)
        .map(|mut v| v["data"].take())
        .filter(|d| !d.is_null()))
}

fn archive_search(kind: &str, filter: (&str, &str)) -> String {
    let params = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(filter.0, filter.1)
        .append_pair("sort", "desc")
        .append_pair("limit", &ARCHIVE_LISTING_LIMIT.to_string())
        .finish();
    format!("{kind}/search?{params}")
}

fn array_of(v: &Option<Value>) -> &[Value] {
    v.as_ref()
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

async fn read_arctic_shift(
    target: &Target,
    timeout: f64,
    cx: &WebCx,
) -> Result<Option<Page>, Aborted> {
    if let Some(post_id) = &target.post_id {
        let tree = {
            let mut tree = url::form_urlencoded::Serializer::new(String::new());
            tree.append_pair("link_id", post_id)
                .append_pair("limit", &ARCHIVE_COMMENT_LIMIT.to_string());
            if let Some(c) = &target.comment_id {
                tree.append_pair("parent_id", &format!("t1_{c}"));
            }
            tree.finish()
        };
        let posts_query = format!("posts/ids?ids={post_id}");
        let tree_query = format!("comments/tree?{tree}");
        let (posts, comments) = futures::join!(
            archive(&posts_query, timeout, cx),
            archive(&tree_query, timeout, cx)
        );
        let (posts, comments) = (posts?, comments?);
        return Ok(thread_from_things(
            array_of(&posts).first(),
            array_of(&comments),
        ));
    }
    if let Some(sub) = &target.subreddit {
        let posts = archive(&archive_search("posts", ("subreddit", sub)), timeout, cx).await?;
        return Ok(listing_from_things(
            array_of(&posts).iter().map(|d| ("t3", d)),
        ));
    }
    if let Some(user) = &target.user {
        let tab = target.user_tab.as_deref();
        let skip_posts = tab == Some("comments");
        let skip_comments = tab == Some("submitted");
        let (posts, comments) = futures::join!(
            async {
                if skip_posts {
                    Ok(None)
                } else {
                    archive(&archive_search("posts", ("author", user)), timeout, cx).await
                }
            },
            async {
                if skip_comments {
                    Ok(None)
                } else {
                    archive(&archive_search("comments", ("author", user)), timeout, cx).await
                }
            }
        );
        let (posts, comments) = (posts?, comments?);
        let mut things: Vec<(&str, &Value)> = array_of(&posts)
            .iter()
            .map(|d| ("t3", d))
            .chain(array_of(&comments).iter().map(|d| ("t1", d)))
            .collect();
        let created = |d: &Value| d["created_utc"].as_f64().unwrap_or(0.0);
        things.sort_by(|a, b| created(b.1).total_cmp(&created(a.1)));
        return Ok(listing_from_things(
            things.into_iter().take(ARCHIVE_LISTING_LIMIT),
        ));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Redlib mirror
// ---------------------------------------------------------------------------

fn has_class(el: &ElementRef, class: &str) -> bool {
    el.value().classes().any(|c| c == class)
}

fn child_by_class<'a>(el: ElementRef<'a>, class: &str) -> Option<ElementRef<'a>> {
    el.child_elements().find(|c| has_class(c, class))
}

fn query<'a>(el: ElementRef<'a>, selector: &str) -> Option<ElementRef<'a>> {
    el.select(&Selector::parse(selector).ok()?).next()
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn text_of(el: Option<ElementRef>) -> String {
    el.map(|e| collapse_ws(&e.text().collect::<String>()))
        .unwrap_or_default()
}

/// Text of `el` leaving out the subtree of `skip` (DOM removal stand-in).
fn text_without(el: ElementRef, skip: Option<ElementRef>) -> String {
    let mut out = String::new();
    for node in el.descendants() {
        if let Node::Text(t) = node.value() {
            if let Some(s) = skip
                && node.ancestors().any(|a| a.id() == s.id())
            {
                continue;
            }
            out.push_str(t);
        }
    }
    collapse_ws(&out)
}

fn without_prefix(text: String, prefix: &str) -> String {
    match text.strip_prefix(prefix) {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// JS `Number.parseInt(s, 10)`.
fn parse_int(s: &str) -> Option<f64> {
    let t = s.trim_start();
    let (sign, rest) = match t.as_bytes().first() {
        Some(b'-') => (-1.0, &t[1..]),
        Some(b'+') => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<f64>().ok().map(|n| n * sign)
}

/// Redlib carries exact counts and timestamps in `title` attributes; the visible text is abbreviated.
fn title_number(el: Option<ElementRef>) -> Option<f64> {
    parse_int(el?.attr("title")?)
}

/// Epoch ms of a `title` timestamp (JS `Date.parse` subset Redlib emits).
fn title_date(el: Option<ElementRef>) -> Option<f64> {
    let s = el?.attr("title")?.trim();
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis() as f64);
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc2822(s) {
        return Some(d.timestamp_millis() as f64);
    }
    let naive = s.trim_end_matches(" UTC").trim_end_matches(" GMT");
    for fmt in [
        "%b %d %Y, %H:%M:%S",
        "%b %e %Y, %H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(naive, fmt) {
            return Some(d.and_utc().timestamp_millis() as f64);
        }
    }
    None
}

fn markdown_of(el: Option<ElementRef>) -> String {
    el.map(|e| html_to_basic_markdown(&e.inner_html()))
        .unwrap_or_default()
}

/// A Redlib `.post` card or highlighted post, without its body.
fn redlib_post(el: ElementRef) -> Post {
    let heading = query(el, ".post_title");
    let flair = heading.and_then(|h| query(h, ".post_flair"));
    let flair_text = text_of(flair);
    // Listing cards link the title to the thread; a thread's own title is bare text.
    let title_link = heading.and_then(|h| {
        h.select(&Selector::parse("a").unwrap())
            .find(|a| flair.is_none_or(|f| !a.ancestors().any(|x| x.id() == f.id())))
    });
    Post {
        title: heading.map(|h| text_without(h, flair)).unwrap_or_default(),
        author: without_prefix(text_of(query(el, ".post_author")), "u/"),
        subreddit: without_prefix(text_of(query(el, ".post_subreddit")), "r/"),
        permalink: absolute_url(title_link.and_then(|a| a.attr("href"))),
        body: String::new(),
        score: title_number(query(el, ".post_score")),
        comments: title_number(query(el, ".post_comments")),
        created: title_date(query(el, ".post_header .created")),
        link: query(el, "#post_url")
            .and_then(|a| a.attr("href"))
            .map(str::to_string),
        flair: Some(flair_text).filter(|f| !f.is_empty()),
    }
}

/// A Redlib `.comment`, in a thread (nested replies) or on a user page (thread link).
fn redlib_comment(el: ElementRef) -> Comment {
    let details = child_by_class(el, "comment_right");
    let summary = details.and_then(|d| child_by_class(d, "comment_data"));
    let author = summary.and_then(|s| query(s, ".comment_author"));
    let replies = details.and_then(|d| child_by_class(d, "replies"));
    // User pages wrap the body in a <p>, which the parser closes before the body's <div class="md">.
    let body = details.and_then(|d| {
        child_by_class(d, "comment_body")
            .and_then(|b| query(b, ".md"))
            .or_else(|| child_by_class(d, "md"))
    });
    let thread_link = summary.and_then(|s| query(s, ".comment_link"));
    Comment {
        author: without_prefix(text_of(author), "u/"),
        body: markdown_of(body),
        score: title_number(
            child_by_class(el, "comment_left").and_then(|l| query(l, ".comment_score")),
        ),
        created: title_date(summary.and_then(|s| query(s, ".created"))),
        is_op: author.is_some_and(|a| has_class(&a, "op")),
        replies: replies
            .map(|r| {
                r.child_elements()
                    .filter(|c| has_class(c, "comment"))
                    .map(redlib_comment)
                    .collect()
            })
            .unwrap_or_default(),
        hidden: 0.0,
        context: thread_link.map(|link| CommentContext {
            post_title: Some(text_of(Some(link))),
            subreddit: Some(without_prefix(
                text_of(summary.and_then(|s| query(s, ".comment_subreddit"))),
                "r/",
            )),
            permalink: Some(absolute_url(link.attr("href"))),
        }),
    }
}

fn parse_redlib(html: &str, target: &Target) -> Option<Page> {
    let doc = Html::parse_document(html);
    let root = doc.root_element();
    if let Some(focus) = query(root, ".post.highlighted") {
        let mut post = redlib_post(focus);
        post.body = markdown_of(query(focus, ".post_body .md"));
        let threads = Selector::parse(".thread").unwrap();
        let comments = doc
            .select(&threads)
            .flat_map(|t| t.child_elements().filter(|c| has_class(c, "comment")))
            .map(redlib_comment)
            .collect();
        return Some(Page::Thread {
            post: Box::new(post),
            comments,
            hidden: 0.0,
        });
    }
    let mut entries = Vec::new();
    for el in doc.select(&Selector::parse(".post, .user-comment").unwrap()) {
        if has_class(&el, "post") {
            entries.push(Entry::Post(redlib_post(el)));
            continue;
        }
        let mut comment = redlib_comment(el);
        // A user page names no author on the user's own comments.
        if comment.author.is_empty() {
            comment.author = target.user.clone().unwrap_or_else(|| "[unknown]".into());
        }
        entries.push(Entry::Comment(comment));
    }
    (!entries.is_empty()).then_some(Page::Listing(entries))
}

async fn read_redlib(target: &Target, timeout: f64, cx: &WebCx) -> Result<Option<Page>, Aborted> {
    let path = if target.path.is_empty() {
        "/"
    } else {
        &target.path
    };
    let result = load_page(
        &format!("https://{REDLIB_HOST}{path}{}", target.search),
        &LoadPageOptions::timeout(timeout),
        &cx.cancel,
    )
    .await?;
    if !result.ok {
        return Ok(None);
    }
    Ok(parse_redlib(&result.content, target))
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn num(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

fn counted(count: Option<f64>, singular: &str, plural: Option<&str>) -> String {
    match count {
        None => String::new(),
        Some(c) if c == 1.0 => format!("{} {singular}", num(c)),
        Some(c) => match plural {
            Some(p) => format!("{} {p}", num(c)),
            None => format!("{} {singular}s", num(c)),
        },
    }
}

fn date(ms: Option<f64>) -> String {
    ms.map(|m| format_iso_date_ms(m as i64)).unwrap_or_default()
}

fn byline(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" · ")
}

fn indent(text: &str, prefix: &str) -> String {
    text.split('\n')
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{prefix}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_comment(comment: &Comment, depth: usize) -> String {
    let prefix = "  ".repeat(depth);
    let author = format!(
        "**u/{}**{}",
        comment.author,
        if comment.is_op { " (OP)" } else { "" }
    );
    let mut md = format!(
        "{prefix}- {}\n",
        byline(&[
            author,
            counted(comment.score, "point", None),
            date(comment.created)
        ])
    );
    if !comment.body.is_empty() {
        md.push_str(&format!(
            "{}\n",
            indent(comment.body.trim(), &format!("{prefix}  "))
        ));
    }
    md.push('\n');
    for reply in &comment.replies {
        md.push_str(&render_comment(reply, depth + 1));
    }
    if comment.hidden > 0.0 {
        md.push_str(&format!(
            "{prefix}  - *… {}*\n",
            counted(Some(comment.hidden), "more reply", Some("more replies"))
        ));
    }
    md
}

fn opt_wrap(v: &str, f: impl Fn(&str) -> String) -> String {
    if v.is_empty() { String::new() } else { f(v) }
}

fn render_thread(post: &Post, comments: &[Comment], hidden: f64, target: &Target) -> String {
    let mut md = format!("# {}\n\n", post.title);
    md.push_str(&format!(
        "{}\n\n",
        byline(&[
            opt_wrap(&post.subreddit, |s| format!("**r/{s}**")),
            format!("u/{}", post.author),
            counted(post.score, "point", None),
            counted(post.comments, "comment", None),
            date(post.created),
            opt_wrap(post.flair.as_deref().unwrap_or(""), |f| format!("[{f}]")),
        ])
    ));
    if let Some(link) = &post.link {
        md.push_str(&format!("**Link:** {link}\n\n"));
    }
    if !post.body.trim().is_empty() {
        md.push_str(&format!("---\n\n{}\n\n", post.body.trim()));
    }
    if !comments.is_empty() || hidden > 0.0 {
        md.push_str(&format!(
            "---\n\n## {}\n\n",
            if target.comment_id.is_some() {
                "Comment thread"
            } else {
                "Comments"
            }
        ));
        for c in comments {
            md.push_str(&render_comment(c, 0));
        }
        if hidden > 0.0 {
            md.push_str(&format!(
                "- *… {}*\n",
                counted(Some(hidden), "more comment", None)
            ));
        }
    }
    md
}

fn listing_title(target: &Target) -> String {
    if let Some(s) = &target.subreddit {
        return format!("r/{s}");
    }
    if let Some(u) = &target.user {
        return format!("u/{u}");
    }
    format!(
        "reddit.com{}",
        if target.path.is_empty() {
            "/"
        } else {
            &target.path
        }
    )
}

fn render_entry(entry: &Entry) -> String {
    match entry {
        Entry::Post(post) => {
            let line = byline(&[
                format!("**{}**", post.title),
                opt_wrap(&post.subreddit, |s| format!("r/{s}")),
                format!("u/{}", post.author),
                counted(post.score, "point", None),
                counted(post.comments, "comment", None),
                date(post.created),
                opt_wrap(post.flair.as_deref().unwrap_or(""), |f| format!("[{f}]")),
            ]);
            format!("- {line}\n  {}\n", post.permalink)
        }
        Entry::Comment(comment) => {
            let ctx = comment.context.as_ref();
            let on = ctx
                .and_then(|c| c.post_title.as_deref())
                .filter(|t| !t.is_empty())
                .map(|t| format!(" on \"{t}\""))
                .unwrap_or_default();
            let line = byline(&[
                format!("Comment by **u/{}**{on}", comment.author),
                opt_wrap(
                    ctx.and_then(|c| c.subreddit.as_deref()).unwrap_or(""),
                    |s| format!("r/{s}"),
                ),
                counted(comment.score, "point", None),
                date(comment.created),
            ]);
            let mut md = format!("- {line}\n");
            if let Some(p) = ctx
                .and_then(|c| c.permalink.as_deref())
                .filter(|p| !p.is_empty())
            {
                md.push_str(&format!("  {p}\n"));
            }
            if !comment.body.is_empty() {
                md.push_str(&format!("{}\n", indent(comment.body.trim(), "  ")));
            }
            md
        }
    }
}

fn render_page(page: &Page, target: &Target) -> String {
    match page {
        Page::Thread {
            post,
            comments,
            hidden,
        } => render_thread(post, comments, *hidden, target),
        Page::Listing(entries) => format!(
            "# {}\n\n{}",
            listing_title(target),
            entries
                .iter()
                .map(render_entry)
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }
}

/// Render Reddit posts, threads, subreddits and user pages, falling back from Reddit's JSON API
/// to a Redlib mirror and then the Arctic Shift archive when a source is blocked or down.
async fn run(url: &str, timeout: f64, cx: &WebCx) -> Result<Option<RenderResult>, Aborted> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Ok(None);
    };
    let Some(target) = parse_target(&parsed) else {
        return Ok(None);
    };
    let fetched_at = now_iso();
    let redlib_note = format!("Fetched via Redlib mirror {REDLIB_HOST} (Reddit API unavailable)");
    for (i, note) in [API_NOTE, redlib_note.as_str(), ARCHIVE_NOTE]
        .into_iter()
        .enumerate()
    {
        let page = match i {
            0 => read_reddit_api(&target, timeout, cx).await?,
            1 => read_redlib(&target, timeout, cx).await?,
            _ => read_arctic_shift(&target, timeout, cx).await?,
        };
        if let Some(page) = page {
            return Ok(Some(build_result(
                &render_page(&page, &target),
                ResultOpts {
                    url,
                    method: "reddit",
                    fetched_at: &fetched_at,
                    notes: vec![note.to_string()],
                    ..Default::default()
                },
            )));
        }
    }
    Ok(None)
}
