//! X (formerly Twitter) URL vocabulary (omp `web/x.ts`) shared by the X reader
//! (`scrapers/twitter.rs`) and the xAI search provider's `x_search` mapping: which hosts serve X,
//! which path segments are account handles, and which page a URL shows.

/// Hosts serving X pages; developer/API subdomains are ordinary web pages.
const X_HOSTS: &[&str] = &[
    "x.com",
    "twitter.com",
    "www.x.com",
    "www.twitter.com",
    "mobile.x.com",
    "mobile.twitter.com",
];

/// First path segments that are X app routes, never account handles.
const APP_ROUTES: &[&str] = &[
    "about",
    "account",
    "bookmarks",
    "communities",
    "compose",
    "download",
    "explore",
    "hashtag",
    "home",
    "i",
    "intent",
    "jobs",
    "login",
    "logout",
    "messages",
    "notifications",
    "privacy",
    "search",
    "settings",
    "share",
    "signup",
    "tos",
];

/// Profile timeline tab an X profile URL shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XProfileTab {
    Posts,
    Replies,
    Media,
}

impl XProfileTab {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Posts => "posts",
            Self::Replies => "replies",
            Self::Media => "media",
        }
    }
}

/// The X page a URL shows, as far as Grok's X tools can read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XTarget {
    /// One post (`/<handle>/status/<id>`, `/i/web/status/<id>`) with its thread.
    Post { id: String },
    /// A profile and one of its timeline tabs.
    Profile { handle: String, tab: XProfileTab },
    /// Post search (`/search?q=`, `/hashtag/<tag>`); `latest` mirrors the Latest tab (`f=live`).
    Search { query: String, latest: bool },
    /// People search (`/search?q=…&f=user`).
    Users { query: String },
    /// An X page no X tool reads (home, explore, lists, followers, …).
    Unsupported,
}

/// Whether a bare, lowercased host serves X pages.
pub fn is_x_host(host: &str) -> bool {
    X_HOSTS.contains(&host)
}

fn is_handle(segment: &str) -> bool {
    (1..=15).contains(&segment.len())
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The account handle a path segment names, or `None` for app routes and invalid handles.
pub fn x_handle(segment: Option<&str>) -> Option<&str> {
    let segment = segment.filter(|s| !s.is_empty())?;
    if !is_handle(segment) || APP_ROUTES.contains(&segment.to_ascii_lowercase().as_str()) {
        return None;
    }
    Some(segment)
}

/// Classify an X URL for the X reader. `None` for non-X URLs so other handlers can claim them.
/// A missing scheme (`www.x.com/jack`) means `https`.
pub fn parse_x_url(url: &str) -> Option<XTarget> {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    let with_scheme = if lower.starts_with("http://") || lower.starts_with("https://") {
        url.to_string()
    } else {
        format!("https://{url}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    if !is_x_host(&parsed.host_str()?.to_ascii_lowercase()) {
        return None;
    }

    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let first = segments.first().copied();
    let second = segments.get(1).copied();
    let param = |name: &str| {
        parsed
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let filter = param("f");

    if first == Some("search") {
        let query = param("q").map(|q| q.trim().to_string()).unwrap_or_default();
        if query.is_empty() {
            return Some(XTarget::Unsupported);
        }
        return Some(match filter.as_deref() {
            Some("user") => XTarget::Users { query },
            Some("media") => XTarget::Search {
                query: format!("{query} filter:media"),
                latest: true,
            },
            f => XTarget::Search {
                query,
                latest: f == Some("live"),
            },
        });
    }
    if first == Some("hashtag")
        && let Some(tag) = second
    {
        return Some(XTarget::Search {
            query: format!("#{tag}"),
            latest: filter.as_deref() == Some("live"),
        });
    }

    // `/<handle>/status/<id>[/photo/1]`, `/i/status/<id>`, `/i/web/status/<id>`
    let skip = if first == Some("i") && second == Some("web") {
        2
    } else {
        1
    };
    let rest = segments.get(skip..).unwrap_or(&[]);
    if let [status, id, ..] = rest
        && *status == "status"
        && (1..=20).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(XTarget::Post { id: id.to_string() });
    }

    let handle = x_handle(first);
    let tab = match second {
        None => Some(XProfileTab::Posts),
        Some("with_replies") => Some(XProfileTab::Replies),
        Some("media") => Some(XProfileTab::Media),
        Some(_) => None,
    };
    if let (Some(handle), Some(tab)) = (handle, tab)
        && segments.len() <= 2
    {
        return Some(XTarget::Profile {
            handle: handle.to_string(),
            tab,
        });
    }
    Some(XTarget::Unsupported)
}
