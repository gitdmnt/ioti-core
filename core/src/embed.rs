//! OWNER: Platform. Files embedded in a reply with Obsidian's embed syntax: `![[/absolute/path]]`, optionally a line range
//! as `#L10` or `#L10-L20` (GitHub's form; Obsidian has none) and an alias after `|` (ignored).
//!
//! The reply keeps the line as written: the app reads the file when it shows the reply, and the Discord
//! bridge when it sends it, so the contents never enter the model's context. Any absolute path may be
//! embedded, as the bot's own file tools read anywhere.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

/// The most text an embed shows (after taking its lines).
pub const MAX_SHOWN: usize = 256 << 10;
/// Files larger than this are not read, even for a few lines.
const MAX_FILE: u64 = 16 << 20;

/// `![[target]]` on one line; the target has no brackets.
pub static EMBED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!\[\[([^\[\]\n]+)\]\]").unwrap());

static RANGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#L(\d+)(?:-L?(\d+))?$").unwrap());

/// What an embed shows.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Embed {
    /// The file's text (its lines, when a range is given). `lang`: the extension, lowercased.
    Text {
        path: String,
        text: String,
        markdown: bool,
        lang: String,
    },
    /// No such file, a directory, or not an absolute path.
    Missing {
        path: String,
    },
    TooLarge {
        path: String,
    },
    NotText {
        path: String,
    },
}

/// The path and 1-based inclusive line range of an embed's target (the text between the brackets).
pub fn parse(target: &str) -> (&str, Option<(usize, usize)>) {
    let target = target.split('|').next().unwrap_or_default().trim();
    let Some(m) = RANGE.captures(target) else {
        return (target, None);
    };
    let from: usize = m[1].parse().unwrap_or(usize::MAX).max(1);
    let to = m
        .get(2)
        .map_or(from, |t| t.as_str().parse().unwrap_or(usize::MAX))
        .max(from);
    (
        target[..m.get(0).unwrap().start()].trim_end(),
        Some((from, to)),
    )
}

/// Reads what the embed `target` shows (see `Embed`).
pub fn read(target: &str) -> Embed {
    let (path, lines) = parse(target);
    let p = Path::new(path);
    let owned = path.to_string();
    let meta = match std::fs::metadata(p) {
        Ok(m) if p.is_absolute() && m.is_file() => m,
        _ => return Embed::Missing { path: owned },
    };
    if meta.len() > MAX_FILE || (lines.is_none() && meta.len() > MAX_SHOWN as u64) {
        return Embed::TooLarge { path: owned };
    }
    let Ok(data) = std::fs::read(p) else {
        return Embed::Missing { path: owned };
    };
    let text = match String::from_utf8(data) {
        Ok(t) if !t.contains('\0') => t,
        _ => return Embed::NotText { path: owned },
    };
    let text = match lines {
        Some((from, to)) => text
            .split_inclusive('\n')
            .skip(from - 1)
            .take(to - from + 1)
            .collect(),
        None => text,
    };
    if text.len() > MAX_SHOWN {
        return Embed::TooLarge { path: owned };
    }
    let lang = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    Embed::Text {
        path: owned,
        text: text.trim_end_matches(['\n', '\r']).to_string(),
        markdown: matches!(lang.as_str(), "md" | "markdown"),
        lang,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_take_an_optional_line_range_and_alias() {
        assert_eq!(parse("/a/b c.md"), ("/a/b c.md", None));
        assert_eq!(parse("/a/b.rs#L3"), ("/a/b.rs", Some((3, 3))));
        assert_eq!(parse("/a/b.rs#L3-L9"), ("/a/b.rs", Some((3, 9))));
        assert_eq!(parse("/a/b.rs#L3-9|x"), ("/a/b.rs", Some((3, 9))));
        assert_eq!(parse("/a/b.rs#L9-L3"), ("/a/b.rs", Some((9, 9))));
        assert_eq!(parse("/a/b.rs#L0"), ("/a/b.rs", Some((1, 1))));
        assert_eq!(parse("/a/b.md#Heading"), ("/a/b.md#Heading", None));
    }

    #[test]
    fn reads_text_lines_and_says_why_it_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).display().to_string();
        std::fs::write(at("n.md"), "# T\n\nbody\n").unwrap();
        std::fs::write(at("a.rs"), "1\n2\n3\n4\n").unwrap();
        std::fs::write(at("bin.dat"), [0u8, 159, 146, 150]).unwrap();
        std::fs::write(at("big.txt"), "x\n".repeat(MAX_SHOWN)).unwrap();
        assert_eq!(
            read(&at("n.md")),
            Embed::Text {
                path: at("n.md"),
                text: "# T\n\nbody".into(),
                markdown: true,
                lang: "md".into()
            }
        );
        let lines = |t: &str| match read(t) {
            Embed::Text { text, markdown, .. } => (text, markdown),
            e => panic!("{e:?}"),
        };
        assert_eq!(
            lines(&format!("{}#L2-L3", at("a.rs"))),
            ("2\n3".into(), false)
        );
        assert_eq!(
            lines(&format!("{}#L4-L99", at("a.rs"))),
            ("4".into(), false)
        );
        assert_eq!(lines(&format!("{}#L9", at("a.rs"))), ("".into(), false));
        assert_eq!(
            lines(&format!("{}#L1-L2", at("big.txt"))),
            ("x\nx".into(), false)
        );
        assert_eq!(
            read(&at("big.txt")),
            Embed::TooLarge {
                path: at("big.txt")
            }
        );
        assert_eq!(
            read(&at("bin.dat")),
            Embed::NotText {
                path: at("bin.dat")
            }
        );
        assert_eq!(read(&at("none")), Embed::Missing { path: at("none") });
        assert_eq!(
            read("n.md"),
            Embed::Missing {
                path: "n.md".into()
            }
        );
        let d = dir.path().display().to_string();
        assert_eq!(read(&d), Embed::Missing { path: d.clone() });
    }
}
