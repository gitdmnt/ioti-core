//! Files a reply embeds (`![[path]]`, see `crate::embed`), expanded for Discord, which has no app to read
//! them. A short text goes in a code block where the embed stands; a longer one, or one with a code fence of
//! its own, goes as a file attached where the embed stands (marked like an image, see `images`). A file that
//! cannot be shown leaves a one-line note. Embeds in code are left as written.

use crate::embed::{self, EMBED, Embed};
use crate::i18n::{Lang, Msg};

/// Texts up to this many characters go in a code block; longer ones are attached.
pub const INLINE_MAX: usize = 1500;

/// The text with its embeds expanded. `attach(file name, bytes)` attaches a file and returns its mark, or
/// `None` when no more can be attached.
pub fn expand(
    text: &str,
    lang: Lang,
    mut attach: impl FnMut(&str, Vec<u8>) -> Option<char>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        let opener = ["```", "~~~"].into_iter().find(|f| t.starts_with(f));
        match (fence, opener) {
            (Some(f), Some(o)) if f == o => fence = None,
            (Some(_), _) => {}
            (None, Some(o)) => fence = Some(o),
            (None, None) => {
                out.push_str(&expand_line(line, lang, &mut attach));
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

fn expand_line(
    line: &str,
    lang: Lang,
    attach: &mut impl FnMut(&str, Vec<u8>) -> Option<char>,
) -> String {
    let mut out = String::new();
    let mut last = 0;
    for m in EMBED.captures_iter(line) {
        let whole = m.get(0).unwrap();
        // Inside an inline code span: shown as code.
        if line[..whole.start()].matches('`').count() % 2 == 1 {
            continue;
        }
        out.push_str(&line[last..whole.start()]);
        last = whole.end();
        let block = match embed::read(&m[1]) {
            Embed::Text {
                path,
                text,
                lang: ext,
                ..
            } => {
                let fenced = text.contains("```") || text.contains("~~~");
                if !fenced && text.chars().count() <= INLINE_MAX {
                    format!("```{ext}\n{text}\n```")
                } else {
                    let name = std::path::Path::new(&path)
                        .file_name()
                        .map_or_else(|| "file.txt".into(), |n| n.to_string_lossy());
                    let mut data = text.into_bytes();
                    data.push(b'\n');
                    match attach(&name, data) {
                        Some(mark) => {
                            out.push(mark);
                            continue;
                        }
                        None => Msg::DiscordEmbedTooLarge { path: &path }.text(lang),
                    }
                }
            }
            Embed::Missing { path } => Msg::DiscordEmbedMissing { path: &path }.text(lang),
            Embed::TooLarge { path } => Msg::DiscordEmbedTooLarge { path: &path }.text(lang),
            Embed::NotText { path } => Msg::DiscordEmbedNotText { path: &path }.text(lang),
        };
        // A block of its own, on its own lines.
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block);
        out.push('\n');
    }
    if last == 0 {
        return line.to_string();
    }
    let rest = &line[last..];
    if !rest.trim().is_empty() {
        out.push_str(rest.trim_start());
    } else if !out.ends_with('\n') {
        out.push_str(rest);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> (String, Vec<(String, Vec<u8>)>) {
        let mut files = Vec::new();
        let out = expand(text, Lang::Ja, |n, d| {
            files.push((n.to_string(), d));
            Some('@')
        });
        (out, files)
    }

    #[test]
    fn short_files_become_code_blocks_long_ones_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).display().to_string();
        std::fs::write(at("a.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        std::fs::write(at("note.md"), "# Note\n\n```sh\nls\n```\n").unwrap();
        std::fs::write(at("long.txt"), "y\n".repeat(INLINE_MAX)).unwrap();

        let (out, files) = run(&format!("中身です:\n![[{}]]\n以上。", at("a.rs")));
        assert_eq!(out, "中身です:\n```rs\nfn a() {}\nfn b() {}\n```\n以上。");
        assert!(files.is_empty());

        let (out, _) = run(&format!("見て ![[{}#L2]] です", at("a.rs")));
        assert_eq!(out, "見て \n```rs\nfn b() {}\n```\nです");

        let (out, files) = run(&format!(
            "![[{}]]\n![[{}|長い]]",
            at("note.md"),
            at("long.txt")
        ));
        assert_eq!(out, "@\n@");
        let names: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(names, ["note.md", "long.txt"]);
        assert_eq!(files[0].1, b"# Note\n\n```sh\nls\n```\n");
    }

    #[test]
    fn code_is_left_alone_and_unreadable_files_leave_a_note() {
        let text = "```md\n![[/nope.md]]\n```\n`![[/nope.md]]`";
        assert_eq!(run(text).0, text);
        assert_eq!(
            run("![[/nope/x.md]]").0,
            "ファイルがありません: `/nope/x.md`\n"
        );
    }
}
