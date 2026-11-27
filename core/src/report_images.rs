//! OWNER: CoreBots. Local images in a report, copied into the app's data folder when the report is filed.
//!
//! A report's Markdown may show images of local files (`![alt](/path.png)`, `![alt](<path>)` or a `file://`
//! URL; the same links the transcript's `localImagePath` takes). Those files live where the author made
//! them (a repository, the screenshot folder) and are often removed or overwritten later, and the transcript
//! only reads images under `data_dir` (`tools::image::read_output`). So `localize` copies each one into the
//! author's thread folder under `tool-outputs` (`report-<stamp>-<n>.<ext>`) and points the link at the copy.
//! The copies go with the thread (a deleted bot, a forget agent's thread) and with a report the forget
//! agent deletes (`forget.rs`).
//!
//! A report that shows an image that is missing or not a readable image is refused, so the author takes
//! it again or drops it while it still can. Images already under `data_dir` are checked, not copied;
//! images larger than `MAX_BYTES` stay as they are. Links in code are not images.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::Core;
use crate::reports::Body;

/// Larger images are left as they are (not copied, the link unchanged).
const MAX_BYTES: u64 = 64 << 20;

/// `![alt](path)` or `![alt](<path>)`, with an optional title. Group 1: the bracketed path, 2: the bare one.
static MD_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"!\[[^\]\n]*\]\(\s*(?:<([^>\n]+)>|([^)\s]+))(?:\s+"[^"\n]*")?\s*\)"#).unwrap()
});

/// Copies the local images `body` shows into `tool-outputs/<thread_id>` and rewrites their links to the
/// copies (`file://` URLs, percent-encoded). Errors, copying nothing, when an image is missing or not an
/// image.
pub fn localize(core: &Core, thread_id: i64, body: &mut Body) -> anyhow::Result<()> {
    let mut texts = texts(body);
    let mut sources: Vec<PathBuf> = Vec::new();
    for t in &texts {
        for (_, p) in links(t) {
            if !sources.contains(&p) {
                sources.push(p);
            }
        }
    }
    if sources.is_empty() {
        return Ok(());
    }
    let data_dir = core.data_dir.canonicalize()?;
    let mut bad = Vec::new();
    let mut copy = Vec::new();
    for p in sources {
        match check(&p, &data_dir) {
            Check::Bad => bad.push(p.display().to_string()),
            Check::Copy(data, ext) => copy.push((p, data, ext)),
            Check::Keep => {}
        }
    }
    anyhow::ensure!(
        bad.is_empty(),
        "the report shows images that are missing or are not readable images: {}. Take them again (and keep \
         them until the report is filed) or remove them from the report, then call again",
        bad.join(", ")
    );
    if copy.is_empty() {
        return Ok(());
    }
    let dir = crate::agent::spill_dir(core, thread_id);
    std::fs::create_dir_all(&dir)?;
    let stamp = crate::now_ms();
    let mut to: BTreeMap<PathBuf, String> = BTreeMap::new();
    for (n, (from, data, ext)) in copy.into_iter().enumerate() {
        let path = dir.join(format!("report-{stamp}-{}.{ext}", n + 1));
        std::fs::write(&path, data)?;
        to.insert(from, file_url(&path));
    }
    for t in &mut texts {
        let mut out = String::clone(t);
        for (span, p) in links(t).into_iter().rev() {
            if let Some(url) = to.get(&p) {
                out.replace_range(span, url);
            }
        }
        **t = out;
    }
    Ok(())
}

enum Check {
    /// Missing, unreadable or not an image.
    Bad,
    /// Under `data_dir`, or too large to copy.
    Keep,
    /// The bytes and the extension of their format.
    Copy(Vec<u8>, &'static str),
}

fn check(p: &Path, data_dir: &Path) -> Check {
    let Ok(real) = p.canonicalize() else {
        return Check::Bad;
    };
    match std::fs::metadata(&real) {
        Ok(m) if m.is_file() && m.len() > MAX_BYTES => return Check::Keep,
        Ok(m) if m.is_file() => {}
        _ => return Check::Bad,
    }
    let Ok(data) = std::fs::read(&real) else {
        return Check::Bad;
    };
    let ext = match ioti_router::sniff_image(&data) {
        None => return Check::Bad,
        Some("image/jpeg") => "jpg",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        Some(_) => "png",
    };
    if real.starts_with(data_dir) {
        Check::Keep
    } else {
        Check::Copy(data, ext)
    }
}

/// Every text of the report the app renders as Markdown.
fn texts(b: &mut Body) -> Vec<&mut String> {
    let mut out = vec![&mut b.explanation, &mut b.outcome];
    out.extend(b.checks.iter_mut());
    out.extend(b.risks.iter_mut());
    for d in &mut b.decisions {
        out.push(&mut d.question);
        out.push(&mut d.reason);
        out.extend(d.options.iter_mut());
        out.extend(d.recommended.as_mut());
    }
    out
}

/// The local images `text` shows: the span of each link's destination (with its angle brackets) and the
/// path it names.
fn links(text: &str) -> Vec<(Range<usize>, PathBuf)> {
    let code = code_ranges(text);
    MD_IMAGE
        .captures_iter(text)
        .filter(|c| {
            let at = c.get(0).unwrap().start();
            !code.iter().any(|r| r.contains(&at))
        })
        .filter_map(|c| {
            let (span, dest) = match (c.get(1), c.get(2)) {
                (Some(m), _) => (m.start() - 1..m.end() + 1, m.as_str()),
                (None, Some(m)) => (m.range(), m.as_str()),
                _ => return None,
            };
            Some((span, local_path(dest)?))
        })
        .collect()
}

/// The path of a link to a local image, as `localImagePath` (src/images.ts) reads it: absolute or a
/// `file://` URL, with an image extension.
fn local_path(dest: &str) -> Option<PathBuf> {
    let path = match dest.get(..7) {
        Some(s) if s.eq_ignore_ascii_case("file://") => {
            urlencoding::decode(&dest[7..]).ok()?.into_owned()
        }
        _ => dest.to_owned(),
    };
    let ext = Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    (path.starts_with('/') && matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif"))
        .then(|| PathBuf::from(path))
}

/// `file://` URL of an absolute path. Encoded, because the Markdown renderer percent-encodes a bare path
/// with spaces (`Application Support`) and only a `file://` URL is decoded back.
fn file_url(p: &Path) -> String {
    let segments: Vec<String> = p
        .to_string_lossy()
        .split('/')
        .map(|s| urlencoding::encode(s).into_owned())
        .collect();
    format!("file://{}", segments.join("/"))
}

/// Byte ranges of code: fenced blocks and inline code spans.
fn code_ranges(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut fence: Option<(usize, &str)> = None;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|m| t.starts_with(m));
        match (fence, marker) {
            (None, Some(m)) => fence = Some((pos, m)),
            (Some((start, m)), Some(n)) if m == n => {
                out.push(start..pos + line.len());
                fence = None;
            }
            _ => {}
        }
        pos += line.len();
    }
    if let Some((start, _)) = fence {
        out.push(start..text.len());
    }
    let b = text.as_bytes();
    let run = |mut i: usize| {
        let s = i;
        while i < b.len() && b[i] == b'`' {
            i += 1;
        }
        (i, i - s)
    };
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'`' {
            i += 1;
            continue;
        }
        let (after, n) = run(i);
        let mut j = after;
        let mut end = None;
        while j < b.len() {
            if b[j] == b'`' {
                let (k, m) = run(j);
                if m == n {
                    end = Some(k);
                    break;
                }
                j = k;
            } else {
                j += 1;
            }
        }
        match end {
            Some(e) => {
                out.push(i..e);
                i = e;
            }
            None => i = after,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_find_local_images_outside_code() {
        let t = "a ![x](/a/b.png) ![y](</c d/e.JPG> \"t\") ![z](file:///f%20g/h.webp) \
                 ![u](https://x/y.png) ![r](rel.png) [l](/a/b.png) ![t](/a/notes.txt) `![c](/code.png)`\n\
                 ```\n![f](/fenced.png)\n```\n";
        let found: Vec<(String, PathBuf)> = links(t)
            .into_iter()
            .map(|(r, p)| (t[r].to_string(), p))
            .collect();
        assert_eq!(
            found,
            vec![
                ("/a/b.png".into(), PathBuf::from("/a/b.png")),
                ("</c d/e.JPG>".into(), PathBuf::from("/c d/e.JPG")),
                ("file:///f%20g/h.webp".into(), PathBuf::from("/f g/h.webp")),
            ]
        );
    }

    #[test]
    fn file_urls_encode_each_segment() {
        assert_eq!(
            file_url(Path::new("/Users/a/Application Support/x/r-1.png")),
            "file:///Users/a/Application%20Support/x/r-1.png"
        );
    }
}
