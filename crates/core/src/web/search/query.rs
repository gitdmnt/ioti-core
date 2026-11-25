//! Structured web-search query parsing (omp `web/search/query.ts`).
//!
//! Agents habitually embed Google-style directives in search queries — `site:`, `before:`/`after:`,
//! `inurl:`, `filetype:`, quoted phrases, `OR` groups, `-exclusions` — regardless of whether the
//! backing engine parses them. This module turns a raw query into a [`StructuredQuery`] so each
//! provider can map constraints onto native API parameters, rebuild a query string with only the
//! syntax the engine understands ([`format_query`]), and post-filter returned sources leniently
//! ([`apply_query_constraints`]): a constraint dimension that would eliminate every result is
//! dropped and reported rather than returning nothing.

use std::sync::LazyLock;

use regex::Regex;

use super::types::SearchSource;

/// One free-text token of the query (everything that is not a recognized directive).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryTerm {
    /// Term text without quotes or operator prefixes.
    pub text: String,
    /// Quoted exact phrase (`"like this"`) or verbatim-required (`+term`).
    pub phrase: bool,
    /// Excluded via `-term` or `NOT term`.
    pub negated: bool,
    /// OR-group id. Terms sharing an id are alternatives (`a OR b`); groups are contiguous runs.
    pub group: Option<u32>,
}

/// A raw query decomposed into free text plus every recognized constraint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StructuredQuery {
    /// Original query string, verbatim.
    pub raw: String,
    /// Free-text remainder with directives removed; phrases stay quoted, exclusions keep `-`,
    /// OR groups keep `OR`. Empty for directives-only queries.
    pub text: String,
    pub terms: Vec<QueryTerm>,
    /// `site:`/`domain:`/`host:` includes — any-of. Lowercased, scheme stripped, may carry a path.
    pub sites: Vec<String>,
    pub excluded_sites: Vec<String>,
    /// `inurl:` substrings — all must appear in the URL.
    pub in_url: Vec<String>,
    pub excluded_in_url: Vec<String>,
    /// `intitle:` substrings — all must appear in the title.
    pub in_title: Vec<String>,
    pub excluded_in_title: Vec<String>,
    /// `intext:` body substrings. Query-building only (snippets are partial).
    pub in_text: Vec<String>,
    pub excluded_in_text: Vec<String>,
    /// `filetype:`/`ext:` extensions — any-of. Lowercased, no leading dot.
    pub filetypes: Vec<String>,
    pub excluded_filetypes: Vec<String>,
    /// Inclusive lower publish-date bound, ISO `YYYY-MM-DD`.
    pub after: Option<String>,
    /// Exclusive upper publish-date bound, ISO `YYYY-MM-DD`.
    pub before: Option<String>,
    /// Language code from `lang:`/`language:`, lowercased.
    pub lang: Option<String>,
    /// Any directive or boolean operator was recognized.
    pub has_directives: bool,
    /// Any post-filterable constraint is set (sites, url/title terms, filetypes, date bounds).
    pub has_constraints: bool,
}

/// Query-syntax capabilities of a target engine; the zero value yields plain keywords.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuerySyntax {
    pub phrases: bool,
    pub negation: bool,
    pub or: bool,
    pub site: bool,
    pub in_url: bool,
    pub in_title: bool,
    pub in_text: bool,
    pub filetype: bool,
    pub date_range: bool,
}

/// Full Google-style syntax.
pub const GOOGLE_QUERY_SYNTAX: QuerySyntax = QuerySyntax {
    phrases: true,
    negation: true,
    or: true,
    site: true,
    in_url: true,
    in_title: true,
    in_text: true,
    filetype: true,
    date_range: true,
};

/// Result of [`apply_query_constraints`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConstraintFilterResult {
    /// Sources surviving the lenient filter — never empty when the input was non-empty.
    pub sources: Vec<SearchSource>,
    /// Directive renderings of the dimensions that matched zero sources and were relaxed.
    pub dropped: Vec<String>,
}

static DIRECTIVE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([+-]?)([a-z][a-z-]*):(.*)$").unwrap());

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Site,
    InUrl,
    InTitle,
    InText,
    Filetype,
    Before,
    After,
    Lang,
}

struct RawToken {
    text: String,
    quoted: bool,
    quoted_value: bool,
}

fn is_quote(ch: char) -> bool {
    ch == '"' || ch == '\u{201c}' || ch == '\u{201d}'
}

/// JS `\s`: Unicode whitespace plus BOM.
fn is_ws(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

fn tokenize(raw: &str) -> Vec<RawToken> {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < n {
        let ch = chars[i];
        if is_ws(ch) {
            i += 1;
            continue;
        }
        if is_quote(ch) {
            let mut j = i + 1;
            let mut buf = String::new();
            while j < n && !is_quote(chars[j]) {
                buf.push(chars[j]);
                j += 1;
            }
            let t = buf.trim();
            if !t.is_empty() {
                tokens.push(RawToken {
                    text: t.to_string(),
                    quoted: true,
                    quoted_value: false,
                });
            }
            i = j + 1;
            continue;
        }
        // Bare word; a quote directly after `name:` swallows the quoted span into the token.
        let mut buf = String::new();
        let mut quoted_value = false;
        while i < n && !is_ws(chars[i]) {
            let c = chars[i];
            if is_quote(c) && buf.ends_with(':') {
                let mut j = i + 1;
                while j < n && !is_quote(chars[j]) {
                    buf.push(chars[j]);
                    j += 1;
                }
                quoted_value = true;
                i = j + 1;
                continue;
            }
            if is_quote(c) {
                break;
            }
            buf.push(c);
            i += 1;
        }
        if !buf.is_empty() {
            tokens.push(RawToken {
                text: buf,
                quoted: false,
                quoted_value,
            });
        }
    }
    split_parens(tokens)
}

/// Split leading `(` and unbalanced trailing `)` into standalone tokens so `(react OR vue)` parses
/// while `site:wikipedia.org/Foo_(bar)` stays whole.
fn split_parens(tokens: Vec<RawToken>) -> Vec<RawToken> {
    let paren = |t: &str| RawToken {
        text: t.to_string(),
        quoted: false,
        quoted_value: false,
    };
    let mut out = Vec::new();
    for tok in tokens {
        if tok.quoted || tok.quoted_value {
            out.push(tok);
            continue;
        }
        let mut text = tok.text.as_str();
        while let Some(rest) = text.strip_prefix('(') {
            out.push(paren("("));
            text = rest;
        }
        let mut trailing = 0;
        while let Some(body) = text.strip_suffix(')') {
            let depth: i32 = body
                .chars()
                .map(|c| match c {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                })
                .sum();
            if depth > 0 {
                break;
            }
            text = body;
            trailing += 1;
        }
        if !text.is_empty() {
            out.push(paren(text));
        }
        for _ in 0..trailing {
            out.push(paren(")"));
        }
    }
    out
}

fn iso_date(year: u32, month: u32, day: u32) -> Option<String> {
    if !(1000..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(format!("{year}-{month:02}-{day:02}"))
}

static YMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})(?:[-/.](\d{1,2})(?:[-/.](\d{1,2}))?)?$").unwrap());
static MDY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,2})[-/.](\d{1,2})[-/.](\d{4})$").unwrap());

/// Parse a `before:`/`after:` value into ISO `YYYY-MM-DD`. Accepts `YYYY`, `YYYY-MM`,
/// `YYYY-MM-DD` (also `/`, `.`) and `MM/DD/YYYY` (day-first when the first field exceeds 12).
/// Bare years/months resolve to the first day of the period.
pub fn parse_date_value(value: &str) -> Option<String> {
    let t = value.trim();
    let num = |s: Option<regex::Match>| s.map_or(1, |m| m.as_str().parse::<u32>().unwrap_or(0));
    if let Some(m) = YMD_RE.captures(t) {
        return iso_date(num(m.get(1)), num(m.get(2)), num(m.get(3)));
    }
    if let Some(m) = MDY_RE.captures(t) {
        let (mut month, mut day) = (num(m.get(1)), num(m.get(2)));
        if month > 12 && day <= 12 {
            std::mem::swap(&mut month, &mut day);
        }
        return iso_date(num(m.get(3)), month, day);
    }
    None
}

static SCHEME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9+.-]*://").unwrap());

/// Lowercase a `site:` value and strip scheme, `*.` wildcard, and trailing slash/dot.
fn normalize_site(value: &str) -> String {
    let lower = value.trim().to_lowercase();
    let mut site = SCHEME_RE.replace(&lower, "").into_owned();
    if let Some(rest) = site.strip_prefix("*.") {
        site = rest.to_string();
    }
    site.trim_end_matches(['/', '.']).to_string()
}

fn directive_field(name: &str) -> Option<Field> {
    Some(match name {
        "site" | "domain" | "host" => Field::Site,
        "inurl" | "url" => Field::InUrl,
        "intitle" | "title" => Field::InTitle,
        "intext" | "inbody" | "inanchor" => Field::InText,
        "filetype" | "ext" => Field::Filetype,
        "before" | "until" => Field::Before,
        "after" | "since" => Field::After,
        "lang" | "language" => Field::Lang,
        _ => return None,
    })
}

/// `allin*:` directives that capture every following plain term.
fn all_mode(name: &str) -> Option<Field> {
    Some(match name {
        "allintitle" => Field::InTitle,
        "allinurl" => Field::InUrl,
        "allintext" => Field::InText,
        _ => return None,
    })
}

/// Operator/paren tokens and recognized directives — anything a bare `name:` must not adopt.
fn is_reserved_token(text: &str) -> bool {
    if matches!(
        text,
        "(" | ")" | "OR" | "AND" | "NOT" | "|" | "||" | "&&" | "!"
    ) {
        return true;
    }
    let Some(m) = DIRECTIVE_PATTERN.captures(text) else {
        return false;
    };
    let name = m[2].to_lowercase();
    directive_field(&name).is_some() || all_mode(&name).is_some()
}

struct Parser {
    q: StructuredQuery,
    negate_next: bool,
    or_pending: bool,
    last_was_term: bool,
    group_seq: u32,
    all_mode: Option<Field>,
}

impl Parser {
    fn push_constraint(&mut self, field: Field, value: &str, negated: bool) {
        let q = &mut self.q;
        q.has_directives = true;
        self.or_pending = false;
        self.last_was_term = false;
        let v = value.trim();
        if v.is_empty() {
            return;
        }
        let list = match (field, negated) {
            (Field::Site, _) => {
                let site = normalize_site(v);
                if !site.is_empty() {
                    if negated {
                        &mut q.excluded_sites
                    } else {
                        &mut q.sites
                    }
                    .push(site);
                }
                return;
            }
            (Field::Filetype, _) => {
                let ext = v.to_lowercase().trim_start_matches('.').to_string();
                if !ext.is_empty() {
                    if negated {
                        &mut q.excluded_filetypes
                    } else {
                        &mut q.filetypes
                    }
                    .push(ext);
                }
                return;
            }
            (Field::InUrl, false) => &mut q.in_url,
            (Field::InUrl, true) => &mut q.excluded_in_url,
            (Field::InTitle, false) => &mut q.in_title,
            (Field::InTitle, true) => &mut q.excluded_in_title,
            (Field::InText, false) => &mut q.in_text,
            (Field::InText, true) => &mut q.excluded_in_text,
            _ => return,
        };
        list.push(v.to_string());
    }

    fn push_term(&mut self, text: &str, phrase: bool) {
        let negated = self.negate_next;
        self.negate_next = false;
        if let Some(mode) = self.all_mode {
            self.push_constraint(mode, text, negated);
            return;
        }
        let mut term = QueryTerm {
            text: text.to_string(),
            phrase,
            negated,
            group: None,
        };
        if self.or_pending
            && self.last_was_term
            && let Some(prev) = self.q.terms.last_mut()
        {
            let g = *prev.group.get_or_insert_with(|| {
                self.group_seq += 1;
                self.group_seq
            });
            term.group = Some(g);
        }
        self.or_pending = false;
        self.last_was_term = true;
        self.q.terms.push(term);
    }
}

/// Parse a raw query into a [`StructuredQuery`]. Lenient: unknown `name:value` tokens stay in the
/// free text verbatim, and a directive with an unparseable value (`before:someday`) degrades to a
/// plain term.
pub fn parse_search_query(raw: &str) -> StructuredQuery {
    let mut p = Parser {
        q: StructuredQuery {
            raw: raw.to_string(),
            ..Default::default()
        },
        negate_next: false,
        or_pending: false,
        last_was_term: false,
        group_seq: 0,
        all_mode: None,
    };
    let tokens = tokenize(raw);
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        idx += 1;
        if tok.quoted {
            p.push_term(&tok.text, true);
            continue;
        }
        match tok.text.as_str() {
            "(" | ")" => continue,
            "OR" | "|" | "||" => {
                p.or_pending = true;
                p.q.has_directives = true;
                continue;
            }
            "AND" | "&&" => {
                p.q.has_directives = true;
                continue;
            }
            "NOT" | "!" => {
                p.negate_next = true;
                p.q.has_directives = true;
                continue;
            }
            "-" | "+" => {
                // `-"exact phrase"` tokenizes as `-` + phrase; carry the negation over.
                if tok.text == "-" && tokens.get(idx).is_some_and(|t| t.quoted) {
                    p.negate_next = true;
                }
                continue;
            }
            _ => {}
        }

        if let Some(m) = DIRECTIVE_PATTERN.captures(&tok.text) {
            let name = m[2].to_lowercase();
            let sign_neg = &m[1] == "-";
            if let Some(mode) = all_mode(&name) {
                p.all_mode = Some(mode);
                p.q.has_directives = true;
                let inline = m[3].trim();
                if !inline.is_empty() {
                    p.push_constraint(mode, inline, sign_neg);
                }
                p.or_pending = false;
                p.last_was_term = false;
                continue;
            }
            if let Some(field) = directive_field(&name) {
                let mut value = m[3].trim().to_string();
                // `site: example.com` — adopt the next plain token as the value.
                if value.is_empty()
                    && let Some(next) = tokens.get(idx)
                    && (next.quoted || !is_reserved_token(&next.text))
                {
                    value = next.text.trim().to_string();
                    idx += 1;
                }
                if value.is_empty() {
                    p.q.has_directives = true;
                    continue;
                }
                let negated = sign_neg || p.negate_next;
                p.negate_next = false;
                match field {
                    Field::Before | Field::After => {
                        let Some(iso) = parse_date_value(&value) else {
                            let text = tok.text.clone();
                            p.push_term(&text, false);
                            continue;
                        };
                        if field == Field::Before {
                            p.q.before = Some(iso);
                        } else {
                            p.q.after = Some(iso);
                        }
                        p.q.has_directives = true;
                        p.or_pending = false;
                        p.last_was_term = false;
                    }
                    Field::Lang => {
                        p.q.lang = Some(value.to_lowercase());
                        p.q.has_directives = true;
                        p.or_pending = false;
                        p.last_was_term = false;
                    }
                    _ => p.push_constraint(field, &value, negated),
                }
                continue;
            }
        }

        // Plain term with optional +/- prefix.
        let text = tok.text.as_str();
        if text.starts_with('-') && text.chars().count() > 1 {
            p.negate_next = true;
            p.q.has_directives = true;
            let text = text.trim_start_matches('-');
            if text.is_empty() {
                continue;
            }
            if let Some(m) = DIRECTIVE_PATTERN.captures(text)
                && let Some(field) = directive_field(&m[2].to_lowercase())
                && !matches!(field, Field::Before | Field::After | Field::Lang)
            {
                p.negate_next = false;
                let v = m[3].trim().to_string();
                p.push_constraint(field, &v, true);
                continue;
            }
            p.push_term(text, false);
            continue;
        }
        if let Some(rest) = text.strip_prefix('+')
            && !rest.is_empty()
        {
            // Legacy Google `+term`: verbatim/required — treat as an exact phrase.
            p.push_term(rest, true);
            p.q.has_directives = true;
            continue;
        }
        let text = text.to_string();
        p.push_term(&text, false);
    }

    let mut q = p.q;
    q.text = render_terms(
        &q.terms,
        &QuerySyntax {
            phrases: true,
            negation: true,
            or: true,
            ..Default::default()
        },
    );
    q.has_constraints = !q.sites.is_empty()
        || !q.excluded_sites.is_empty()
        || !q.in_url.is_empty()
        || !q.excluded_in_url.is_empty()
        || !q.in_title.is_empty()
        || !q.excluded_in_title.is_empty()
        || !q.filetypes.is_empty()
        || !q.excluded_filetypes.is_empty()
        || q.before.is_some()
        || q.after.is_some();
    q
}

/// Quote a directive value when it contains whitespace.
fn quote_value(value: &str) -> String {
    if value.chars().any(is_ws) {
        format!("\"{value}\"")
    } else {
        value.to_string()
    }
}

fn render_terms(terms: &[QueryTerm], syntax: &QuerySyntax) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < terms.len() {
        let term = &terms[i];
        if let Some(g) = term.group
            && syntax.or
        {
            let mut members = Vec::new();
            let mut j = i;
            while j < terms.len() && terms[j].group == Some(g) {
                if let Some(r) = render_term(&terms[j], syntax) {
                    members.push(r);
                }
                j += 1;
            }
            i = j;
            if members.len() > 1 {
                parts.push(format!("({})", members.join(" OR ")));
            } else if let Some(m) = members.pop() {
                parts.push(m);
            }
            continue;
        }
        if let Some(r) = render_term(term, syntax) {
            parts.push(r);
        }
        i += 1;
    }
    parts.join(" ")
}

fn render_term(term: &QueryTerm, syntax: &QuerySyntax) -> Option<String> {
    if term.negated && !syntax.negation {
        return None;
    }
    let body = if term.phrase && syntax.phrases {
        format!("\"{}\"", term.text)
    } else {
        term.text.clone()
    };
    Some(if term.negated {
        format!("-{body}")
    } else {
        body
    })
}

/// Rebuild a query string for an engine with the given syntax. Unsupported constraints are
/// omitted. Never empty for a non-empty input: a directives-only query falls back to the
/// constraint values as keywords, then to `raw`.
pub fn format_query(q: &StructuredQuery, syntax: &QuerySyntax) -> String {
    let mut parts: Vec<String> = Vec::new();
    let text = render_terms(&q.terms, syntax);
    if !text.is_empty() {
        parts.push(text);
    }
    if syntax.site {
        if q.sites.len() > 1 && syntax.or {
            let s: Vec<String> = q.sites.iter().map(|s| format!("site:{s}")).collect();
            parts.push(format!("({})", s.join(" OR ")));
        } else {
            parts.extend(q.sites.iter().map(|s| format!("site:{s}")));
        }
        parts.extend(q.excluded_sites.iter().map(|s| format!("-site:{s}")));
    }
    if syntax.in_url {
        parts.extend(q.in_url.iter().map(|v| format!("inurl:{}", quote_value(v))));
        parts.extend(
            q.excluded_in_url
                .iter()
                .map(|v| format!("-inurl:{}", quote_value(v))),
        );
    }
    if syntax.in_title {
        parts.extend(
            q.in_title
                .iter()
                .map(|v| format!("intitle:{}", quote_value(v))),
        );
        parts.extend(
            q.excluded_in_title
                .iter()
                .map(|v| format!("-intitle:{}", quote_value(v))),
        );
    }
    if syntax.in_text {
        parts.extend(
            q.in_text
                .iter()
                .map(|v| format!("intext:{}", quote_value(v))),
        );
        parts.extend(
            q.excluded_in_text
                .iter()
                .map(|v| format!("-intext:{}", quote_value(v))),
        );
    }
    if syntax.filetype {
        if q.filetypes.len() > 1 && syntax.or {
            let f: Vec<String> = q
                .filetypes
                .iter()
                .map(|f| format!("filetype:{f}"))
                .collect();
            parts.push(format!("({})", f.join(" OR ")));
        } else {
            parts.extend(q.filetypes.iter().map(|f| format!("filetype:{f}")));
        }
        parts.extend(
            q.excluded_filetypes
                .iter()
                .map(|f| format!("-filetype:{f}")),
        );
    }
    if syntax.date_range {
        if let Some(a) = &q.after {
            parts.push(format!("after:{a}"));
        }
        if let Some(b) = &q.before {
            parts.push(format!("before:{b}"));
        }
    }
    let mut result = parts.join(" ").trim().to_string();
    if result.is_empty() {
        let fallback: Vec<&str> = q
            .sites
            .iter()
            .chain(&q.in_title)
            .chain(&q.in_url)
            .chain(&q.in_text)
            .chain(&q.filetypes)
            .map(String::as_str)
            .collect();
        result = fallback.join(" ").trim().to_string();
    }
    if result.is_empty() {
        q.raw.trim().to_string()
    } else {
        result
    }
}

/// Engine query for a credential-free HTML engine. Path-carrying `site:` and all `inurl:` values
/// zero-match across the scraper set, so they are demoted to plain keywords before formatting
/// (negated forms pass through); the pipeline post-filter enforces them. Directive-free queries
/// pass through byte-identical.
pub fn format_scraper_query(query: &str, parsed: &StructuredQuery, syntax: &QuerySyntax) -> String {
    if !parsed.has_directives {
        return query.to_string();
    }
    let mut downgraded = parsed.clone();
    let demoted = parsed
        .sites
        .iter()
        .filter(|s| s.contains('/'))
        .chain(&parsed.in_url)
        .map(|text| QueryTerm {
            text: text.clone(),
            ..Default::default()
        });
    downgraded.terms.extend(demoted);
    downgraded.sites.retain(|s| !s.contains('/'));
    downgraded.in_url.clear();
    format_query(&downgraded, syntax)
}

/// Hostname (lowercased) and pathname of a URL.
fn host_and_path(url: &str) -> Option<(String, String)> {
    let u = url::Url::parse(url).ok()?;
    let host = match u.host() {
        Some(url::Host::Ipv6(a)) => format!("[{a}]"),
        Some(h) => h.to_string(),
        None => String::new(),
    };
    Some((host.to_lowercase(), u.path().to_string()))
}

/// `site:` matcher: exact host or subdomain; a site path must prefix the URL path.
pub fn matches_site(url: &str, site: &str) -> bool {
    let Some((host, path)) = host_and_path(url) else {
        return false;
    };
    let (site_host, site_path) = match site.find('/') {
        Some(i) => (&site[..i], &site[i..]),
        None => (site, ""),
    };
    if host != site_host && !host.ends_with(&format!(".{site_host}")) {
        return false;
    }
    site_path.is_empty() || path.to_lowercase().starts_with(&site_path.to_lowercase())
}

fn matches_filetype(url: &str, ext: &str) -> bool {
    host_and_path(url).is_some_and(|(_, path)| path.to_lowercase().ends_with(&format!(".{ext}")))
}

static RELATIVE_AGE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(\d+)\s*(minute|min|hour|hr|day|week|month|mo|year|yr|[mhdwy])s?\s+ago$")
        .unwrap()
});

fn relative_unit_seconds(unit: &str) -> i64 {
    match unit {
        "m" | "min" | "minute" => 60,
        "h" | "hr" | "hour" => 3600,
        "d" | "day" => 86_400,
        "w" | "week" => 604_800,
        "mo" | "month" => 2_592_000,
        "y" | "yr" | "year" => 31_536_000,
        _ => 0,
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `Date.parse` for the date shapes providers return: RFC 3339 / ISO (date-only = UTC midnight,
/// zone-less date-time = local), RFC 2822, `YYYY-MM`, `YYYY`.
pub(crate) fn parse_date_ms(s: &str) -> Option<i64> {
    use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis());
    }
    if let Ok(d) = DateTime::parse_from_rfc2822(s) {
        return Some(d.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
    ] {
        if let Ok(d) = DateTime::parse_from_str(s, fmt) {
            return Some(d.timestamp_millis());
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(d) = NaiveDateTime::parse_from_str(s, fmt) {
            return Local
                .from_local_datetime(&d)
                .earliest()
                .map(|d| d.timestamp_millis());
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(&format!("{s}-01"), "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        let d = NaiveDate::from_ymd_opt(s.parse().ok()?, 1, 1)?;
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    None
}

/// Best-effort publish time (ms epoch) from `age_seconds`, ISO, or relative dates.
fn source_time(source: &SearchSource) -> Option<i64> {
    if let Some(age) = source.age_seconds {
        return Some(now_ms() - age * 1000);
    }
    let published = source.published_date.as_deref()?;
    if let Some(rel) = RELATIVE_AGE_PATTERN.captures(published.trim()) {
        let n: i64 = rel[1].parse().unwrap_or(0);
        let seconds = n.saturating_mul(relative_unit_seconds(&rel[2].to_lowercase()));
        return (seconds > 0).then(|| now_ms() - seconds * 1000);
    }
    parse_date_ms(published)
}

/// Strict per-source check: every filterable dimension must pass. Undated sources pass date bounds.
pub fn matches_query_constraints(source: &SearchSource, q: &StructuredQuery) -> bool {
    constraint_dimensions(q).iter().all(|d| (d.pred)(source))
}

struct ConstraintDimension<'a> {
    /// Directive rendering for relaxation notes (`site:arxiv.org`).
    label: String,
    pred: Box<dyn Fn(&SearchSource) -> bool + 'a>,
}

fn join_map(items: &[String], f: impl Fn(&String) -> String, sep: &str) -> String {
    items.iter().map(f).collect::<Vec<_>>().join(sep)
}

fn constraint_dimensions(q: &StructuredQuery) -> Vec<ConstraintDimension<'_>> {
    let mut dims = Vec::new();
    let has = |hay: &str, needle: &str| hay.to_lowercase().contains(&needle.to_lowercase());
    if !q.sites.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.sites, |s| format!("site:{s}"), " OR "),
            pred: Box::new(|src| q.sites.iter().any(|s| matches_site(&src.url, s))),
        });
    }
    if !q.excluded_sites.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.excluded_sites, |s| format!("-site:{s}"), " "),
            pred: Box::new(|src| !q.excluded_sites.iter().any(|s| matches_site(&src.url, s))),
        });
    }
    if !q.in_url.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.in_url, |v| format!("inurl:{v}"), " "),
            pred: Box::new(move |src| q.in_url.iter().all(|v| has(&src.url, v))),
        });
    }
    if !q.excluded_in_url.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.excluded_in_url, |v| format!("-inurl:{v}"), " "),
            pred: Box::new(move |src| !q.excluded_in_url.iter().any(|v| has(&src.url, v))),
        });
    }
    if !q.in_title.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.in_title, |v| format!("intitle:{v}"), " "),
            pred: Box::new(move |src| q.in_title.iter().all(|v| has(&src.title, v))),
        });
    }
    if !q.excluded_in_title.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.excluded_in_title, |v| format!("-intitle:{v}"), " "),
            pred: Box::new(move |src| !q.excluded_in_title.iter().any(|v| has(&src.title, v))),
        });
    }
    if !q.filetypes.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.filetypes, |f| format!("filetype:{f}"), " OR "),
            pred: Box::new(|src| q.filetypes.iter().any(|e| matches_filetype(&src.url, e))),
        });
    }
    if !q.excluded_filetypes.is_empty() {
        dims.push(ConstraintDimension {
            label: join_map(&q.excluded_filetypes, |f| format!("-filetype:{f}"), " "),
            pred: Box::new(|src| {
                !q.excluded_filetypes
                    .iter()
                    .any(|e| matches_filetype(&src.url, e))
            }),
        });
    }
    if q.after.is_some() || q.before.is_some() {
        let after_ms = q.after.as_deref().and_then(parse_date_ms);
        let before_ms = q.before.as_deref().and_then(parse_date_ms);
        let label = [
            q.after.as_ref().map(|a| format!("after:{a}")),
            q.before.as_ref().map(|b| format!("before:{b}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        dims.push(ConstraintDimension {
            label,
            pred: Box::new(move |src| {
                // Undated → cannot prove violation.
                let Some(time) = source_time(src) else {
                    return true;
                };
                !(after_ms.is_some_and(|a| time < a) || before_ms.is_some_and(|b| time >= b))
            }),
        });
    }
    dims
}

/// Lenient post-filter: applies each constraint dimension in turn, skipping (and reporting) any
/// dimension that would eliminate every remaining source.
pub fn apply_query_constraints(
    sources: &[SearchSource],
    q: &StructuredQuery,
) -> ConstraintFilterResult {
    let mut current = sources.to_vec();
    let mut dropped = Vec::new();
    if current.is_empty() {
        return ConstraintFilterResult {
            sources: current,
            dropped,
        };
    }
    for dim in constraint_dimensions(q) {
        let kept: Vec<SearchSource> = current.iter().filter(|s| (dim.pred)(s)).cloned().collect();
        if kept.is_empty() {
            dropped.push(dim.label);
        } else {
            current = kept;
        }
    }
    ConstraintFilterResult {
        sources: current,
        dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(title: &str, url: &str) -> SearchSource {
        SearchSource {
            title: title.into(),
            url: url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn parses_directives_phrases_and_or_groups() {
        let q = parse_search_query(
            r#"rust "async traits" (tokio OR smol) -nightly site:https://GitHub.com/ before:2024 filetype:.PDF"#,
        );
        assert_eq!(q.sites, vec!["github.com"]);
        assert_eq!(q.filetypes, vec!["pdf"]);
        assert_eq!(q.before.as_deref(), Some("2024-01-01"));
        assert_eq!(q.text, r#"rust "async traits" (tokio OR smol) -nightly"#);
        assert!(q.has_directives && q.has_constraints);
    }

    #[test]
    fn unknown_and_invalid_directives_stay_terms() {
        let q = parse_search_query("TS2345: before:someday http://x.y");
        assert_eq!(q.before, None);
        assert_eq!(q.text, "TS2345: before:someday http://x.y");
        assert!(!q.has_constraints);
    }

    #[test]
    fn lenient_value_and_negated_site() {
        let q = parse_search_query("site: example.com -site:spam.com intitle:\"budget tips\"");
        assert_eq!(q.sites, vec!["example.com"]);
        assert_eq!(q.excluded_sites, vec!["spam.com"]);
        assert_eq!(q.in_title, vec!["budget tips"]);
        assert_eq!(q.text, "");
    }

    #[test]
    fn parse_date_value_variants() {
        assert_eq!(parse_date_value("2024-3").as_deref(), Some("2024-03-01"));
        assert_eq!(
            parse_date_value("25/12/2023").as_deref(),
            Some("2023-12-25")
        );
        assert_eq!(
            parse_date_value("12/25/2023").as_deref(),
            Some("2023-12-25")
        );
        assert_eq!(parse_date_value("13/13/2023"), None);
    }

    #[test]
    fn format_query_respects_syntax_and_fallback() {
        let q = parse_search_query(r#""exact" -bad site:a.com site:b.com after:2023-05-01"#);
        assert_eq!(
            format_query(&q, &GOOGLE_QUERY_SYNTAX),
            r#""exact" -bad (site:a.com OR site:b.com) after:2023-05-01"#
        );
        assert_eq!(format_query(&q, &QuerySyntax::default()), "exact");
        let only = parse_search_query("site:a.com");
        assert_eq!(format_query(&only, &QuerySyntax::default()), "a.com");
    }

    #[test]
    fn scraper_query_demotes_paths_and_inurl() {
        let raw = "foo site:github.com/anthropics inurl:docs site:x.org";
        let q = parse_search_query(raw);
        assert_eq!(
            format_scraper_query(raw, &q, &GOOGLE_QUERY_SYNTAX),
            "foo github.com/anthropics docs site:x.org"
        );
        let plain = "  plain  query ";
        assert_eq!(
            format_scraper_query(plain, &parse_search_query(plain), &GOOGLE_QUERY_SYNTAX),
            plain
        );
    }

    #[test]
    fn apply_constraints_relaxes_empty_dimensions() {
        let q = parse_search_query("x site:arxiv.org filetype:pdf");
        let sources = vec![
            src("a", "https://www.arxiv.org/abs/1"),
            src("b", "https://example.com/c.pdf"),
        ];
        let r = apply_query_constraints(&sources, &q);
        assert_eq!(r.sources, vec![sources[0].clone()]);
        assert_eq!(r.dropped, vec!["filetype:pdf"]);
    }

    #[test]
    fn date_bounds_filter_dated_sources() {
        let q = parse_search_query("after:2024-01-01");
        let mut old = src("old", "https://a.com");
        old.published_date = Some("2020-06-01".into());
        let mut new = src("new", "https://b.com");
        new.published_date = Some("2 days ago".into());
        let undated = src("u", "https://c.com");
        let r = apply_query_constraints(&[old, new.clone(), undated.clone()], &q);
        assert_eq!(r.sources, vec![new, undated]);
        assert!(r.dropped.is_empty());
    }
}
