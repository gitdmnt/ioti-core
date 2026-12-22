//! OWNER: Platform. What a reply sent through an entrance (`platform.rs`) shows: its images, as attachments of the
//! message part that shows them, and the files it embeds (design-platform-abstraction 4.3). Whether a file may go
//! out is the channel's trust, the same for every entrance; how parts and attachments fit a message is the
//! entrance's (Discord's limits are ioti-discord's).
//!
//! A reply shows an image when the final text has a Markdown image of a local file (`![alt](path)`, the
//! path absolute, relative to the bot's working directory, or a `file://` URL), or when `image_generate`
//! saved it during the turn (the images the app shows under that tool block). Files of any type in directories
//! the host configured for attachments are sent. Files the reply embeds (`![[path]]`) are expanded first
//! (`embeds`); a long one is attached like an image, with a mark where the embed stood. A Markdown link to a
//! local `.html` file (`[label](path)`) in those directories is attached the same way, the link becoming its label.
//!
//! A reply in a channel attaches Markdown images (files of any type) only from directories allowed by the host, and generated
//! images under those same roots; embedded files are not expanded and `.html` links are not attached.
//!
//! The text keeps a mark (one private-use character) where each image goes: the Markdown image becomes
//! its alt text, a bare path of an attached image becomes the file name, and a generated image the text
//! does not mention goes after the text. The entrance splits the reply; each image goes with the first part
//! holding its mark (`mark_index`), and the marks are removed before sending.

mod embeds;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use ioti_router::{Content, Message};
use regex::Regex;
use sha2::Digest as _;

use crate::i18n::Lang;

/// At most this many images per reply; further ones stay as text.
pub const MAX_IMAGES: usize = 20;
/// Files larger than this are not read.
const MAX_SOURCE: u64 = 64 << 20;
/// The first mark (Supplementary Private Use Area-A): image `i` is `MARK + i`.
const MARK: u32 = 0xF0000;

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    /// The attachment's file name: ASCII, with the extension of its format (the entrance changes it when it
    /// re-encodes the image), unique in the reply.
    pub name: String,
    pub data: Vec<u8>,
}

/// A reply ready to send: the text with marks, and the images they point to.
#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    pub images: Vec<Image>,
}

/// Where image files may come from. The host provides `allowed`; `cwd` and `outputs` locate relative and
/// generated paths but do not themselves grant access. With no `allowed` directory no image is readable.
pub struct Roots {
    pub cwd: PathBuf,
    pub outputs: PathBuf,
    pub allowed: Vec<PathBuf>,
}

impl Roots {
    /// Creates roots with the supplied directories allowed for attachments.
    pub fn new(cwd: PathBuf, outputs: PathBuf, allowed: Vec<PathBuf>) -> Self {
        Self {
            cwd,
            outputs,
            allowed,
        }
    }

    fn allows(&self, real: &Path) -> bool {
        self.allowed
            .iter()
            .any(|r| ioti_platform::fs::canonicalize(r).is_ok_and(|r| real.starts_with(r)))
    }

    /// The real path of `path` (absolute, `file://`, or relative to the working directory).
    fn resolve(&self, path: &str) -> Option<PathBuf> {
        let path = path.trim();
        let p = if let Some(rest) = file_url_path(path) {
            PathBuf::from(urlencoding::decode(rest).ok()?.into_owned())
        } else if has_scheme(path) {
            return None;
        } else if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.cwd.join(path)
        };
        let real = ioti_platform::fs::canonicalize(p).ok()?;
        (real.is_file() && self.allows(&real)).then_some(real)
    }
}

/// The path of a `file://` URL, not decoded: `/a/b` of `file:///a/b`, and `C:/a/b` of `file:///C:/a/b` (how a URL
/// writes a Windows path, which has no leading `/`). None for anything else.
pub(crate) fn file_url_path(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("file://")?;
    Some(match rest.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => &rest[1..],
        _ => rest,
    })
}

/// `https:`, `data:`, ... A Windows drive letter is one letter, so `C:\a` is not one.
fn has_scheme(s: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]+:").unwrap());
    RE.is_match(s)
}

fn mark(i: usize) -> char {
    char::from_u32(MARK + i as u32).unwrap()
}

/// The image a mark stands for.
pub fn mark_index(c: char) -> Option<usize> {
    let n = c as u32;
    (MARK..MARK + MAX_IMAGES as u32)
        .contains(&n)
        .then(|| (n - MARK) as usize)
}

fn is_mark(c: char) -> bool {
    (MARK..=MARK + 0xFFFF).contains(&(c as u32))
}

/// The text without marks.
pub fn unmark(text: &str) -> String {
    text.chars().filter(|&c| !is_mark(c)).collect()
}
/// Paths of the images `image_generate` saved during the turn (the tool-output copies, as the transcript
/// shows them; copies in `dir` are not repeated).
pub fn generated(turn: &[Message], outputs: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for m in turn {
        let Message::ToolResult {
            tool_name,
            content,
            is_error: false,
            ..
        } = m
        else {
            continue;
        };
        if tool_name != crate::tools::image::NAME {
            continue;
        }
        for c in content {
            let Content::Text { text } = c else { continue };
            for line in text.lines().map(str::trim) {
                let p = Path::new(line);
                if p.is_absolute() && p.starts_with(outputs) && image_ext(p) {
                    paths.push(p.to_path_buf());
                }
            }
        }
    }
    paths
}

fn image_ext(p: &Path) -> bool {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default();
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp"
    )
}

/// `![alt](path)`, `![alt](<path with spaces>)`, with an optional title.
static MD_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"!\[([^\]\n]*)\]\(\s*(?:<([^>\n]+)>|([^)\s]+))(?:\s+"[^"\n]*")?\s*\)"#).unwrap()
});

/// `[label](path)`, `[label](<path with spaces>)`, with an optional title.
static MD_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\[([^\[\]\n]*)\]\(\s*(?:<([^>\n]+)>|([^)\s]+))(?:\s+"[^"\n]*")?\s*\)"#).unwrap()
});

fn html_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html"))
}

struct Collect<'a> {
    roots: &'a Roots,
    images: Vec<Image>,
    /// Per image: its real path and content hash, to attach each once.
    keys: Vec<(PathBuf, [u8; 32])>,
    names: HashSet<String>,
}

impl Collect<'_> {
    /// The index of the file at `real`, reading it the first time.
    fn add(&mut self, real: &Path) -> Option<usize> {
        if let Some(i) = self.keys.iter().position(|(p, _)| p == real) {
            return Some(i);
        }
        if self.images.len() >= MAX_IMAGES {
            return None;
        }
        if std::fs::metadata(real).ok()?.len() > MAX_SOURCE {
            return None;
        }
        let data = std::fs::read(real).ok()?;
        let own;
        let (ext, fallback) = match ioti_router::sniff_image(&data) {
            Some(mime) => (image_ext_of(mime), "image"),
            None => {
                own = clean_ext(real);
                let ext = match own.as_str() {
                    "" if is_wav(&data) => "wav",
                    "" => "bin",
                    e => e,
                };
                (ext, "file")
            }
        };
        let hash: [u8; 32] = sha2::Sha256::digest(&data).into();
        if let Some(i) = self.keys.iter().position(|(_, h)| *h == hash) {
            return Some(i);
        }
        let stem = real
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(fallback);
        let name = self.unique_name(stem, ext, fallback);
        self.keys.push((real.to_path_buf(), hash));
        self.images.push(Image { name, data });
        Some(self.images.len() - 1)
    }

    /// The index of the HTML file at `real`, the same text attached once.
    fn add_html(&mut self, real: &Path) -> Option<usize> {
        if std::fs::metadata(real).ok()?.len() > MAX_SOURCE {
            return None;
        }
        let name = real.file_name()?.to_string_lossy().into_owned();
        self.add_file(&name, std::fs::read(real).ok()?)
    }

    /// The index of a file an embed attaches (`name`: its file name), the same text attached once.
    fn add_file(&mut self, name: &str, data: Vec<u8>) -> Option<usize> {
        let hash: [u8; 32] = sha2::Sha256::digest(&data).into();
        if let Some(i) = self.keys.iter().position(|(_, h)| *h == hash) {
            return Some(i);
        }
        if self.images.len() >= MAX_IMAGES {
            return None;
        }
        let ext = clean_ext(Path::new(name));
        let stem = Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let name = self.unique_name(stem, if ext.is_empty() { "txt" } else { &ext }, "file");
        // No path: a path names an image (`add`), and embeds of one file may show different lines.
        self.keys.push((PathBuf::new(), hash));
        self.images.push(Image { name, data });
        Some(self.images.len() - 1)
    }

    fn unique_name(&mut self, stem: &str, ext: &str, fallback: &str) -> String {
        let mut clean: String = stem
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if clean.trim_matches('_').is_empty() {
            clean = fallback.into();
        }
        let mut name = format!("{clean}.{ext}");
        let mut n = 2;
        while !self.names.insert(name.clone()) {
            name = format!("{clean}-{n}.{ext}");
            n += 1;
        }
        name
    }
}

/// The extension of `p` with only its ASCII letters and digits, empty when it has none.
fn clean_ext(p: &Path) -> String {
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or_default();
    ext.chars().filter(char::is_ascii_alphanumeric).collect()
}

/// Takes the images out of the final text and expands the files it embeds (see the module docs and
/// `embeds`). Reads files: call off the async runtime.
pub fn prepare(text: &str, generated: &[PathBuf], roots: &Roots, lang: Lang) -> Reply {
    build(text, generated, roots, lang, false)
}

/// The extension of an image of `mime` (what `ioti_router::sniff_image` returns).
pub fn image_ext_of(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

/// Whether `data` starts with a RIFF WAVE header.
fn is_wav(data: &[u8]) -> bool {
    data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE"
}

/// Prepares a channel reply with allowed images and without expanding embeds.
pub fn prepare_public(text: &str, generated: &[PathBuf], roots: &Roots, lang: Lang) -> Reply {
    build(text, generated, roots, lang, true)
}

fn build(text: &str, generated: &[PathBuf], roots: &Roots, lang: Lang, public: bool) -> Reply {
    let mut c = Collect {
        roots,
        images: Vec::new(),
        keys: Vec::new(),
        names: HashSet::new(),
    };
    let text = unmark(text);
    let text = match public {
        true => text,
        false => embeds::expand(&text, lang, |name, data| c.add_file(name, data).map(mark)),
    };
    // Paths as written, with their image, for bare mentions.
    let mut written: Vec<(String, usize)> = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<&str> = None;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        let opener = ["```", "~~~"].into_iter().find(|f| t.starts_with(f));
        match (fence, opener) {
            (Some(f), Some(o)) if f == o => {
                fence = None;
                out.push_str(line);
                continue;
            }
            (Some(_), _) => {
                out.push_str(line);
                continue;
            }
            (None, Some(o)) => {
                fence = Some(o);
                out.push_str(line);
                continue;
            }
            (None, None) => {}
        }
        let mut found: Vec<(bool, regex::Captures)> =
            MD_IMAGE.captures_iter(line).map(|m| (true, m)).collect();
        if !public {
            let links = MD_LINK.captures_iter(line);
            found.extend(
                links
                    .filter(|m| !line[..m.get(0).unwrap().start()].ends_with('!'))
                    .map(|m| (false, m)),
            );
            found.sort_by_key(|(_, m)| m.get(0).unwrap().start());
        }
        let mut last = 0;
        for (image, m) in found {
            let whole = m.get(0).unwrap();
            // Inside an inline code span: shown as code, not attached.
            if whole.start() < last || line[..whole.start()].matches('`').count() % 2 == 1 {
                continue;
            }
            let path = m.get(2).or(m.get(3)).unwrap().as_str();
            let real = if path.starts_with("file://") {
                c.roots.resolve(path)
            } else {
                urlencoding::decode(path)
                    .ok()
                    .and_then(|p| c.roots.resolve(&p))
                    .or_else(|| c.roots.resolve(path))
            };
            let i = match (image, real) {
                (true, Some(real)) => c.add(&real),
                (false, Some(real)) if html_ext(&real) => c.add_html(&real),
                _ => None,
            };
            let Some(i) = i else {
                continue;
            };
            written.push((path.to_string(), i));
            out.push_str(&line[last..whole.start()]);
            out.push(mark(i));
            match m[1].trim() {
                "" if !image => out.push_str(&c.images[i].name),
                label => out.push_str(label),
            }
            last = whole.end();
        }
        out.push_str(&line[last..]);
    }
    let mut text = out;
    let mut tail = Vec::new();
    for p in generated {
        let Some(i) = c
            .roots
            .resolve(&p.to_string_lossy())
            .and_then(|r| c.add(&r))
        else {
            continue;
        };
        let p = p.to_string_lossy().into_owned();
        let placed = text.contains(mark(i));
        match text.find(&p) {
            Some(at) if !placed => text.insert(at, mark(i)),
            None if !placed && !tail.contains(&i) => tail.push(i),
            _ => {}
        }
        written.push((p, i));
    }
    // Longest first, so a path is not cut by a shorter one it starts with. Relative paths are left alone
    // (short ones would match ordinary words).
    written.retain(|(p, _)| Path::new(p).is_absolute() || p.starts_with("file://"));
    written.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    for (p, i) in &written {
        let shown = Path::new(p)
            .file_name()
            .map_or_else(|| c.images[*i].name.clone(), |n| n.to_string_lossy().into());
        text = text.replace(p.as_str(), &shown);
    }
    if !tail.is_empty() {
        let text_ends = text.trim_end().len();
        text.truncate(text_ends);
        text.push('\n');
        text.extend(tail.into_iter().map(mark));
    }
    Reply {
        text,
        images: c.images,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, seed: u8) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(x as u8) ^ seed, (y as u8).wrapping_mul(7), seed])
        });
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// A bot working directory and thread outputs, with a few files.
    fn setup() -> (tempfile::TempDir, Roots) {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots::new(
            dir.path().join("bots/1"),
            dir.path().join("tool-outputs/7"),
            vec![dir.path().join("bots"), dir.path().join("tool-outputs")],
        );
        std::fs::create_dir_all(&roots.cwd).unwrap();
        std::fs::create_dir_all(&roots.outputs).unwrap();
        std::fs::write(roots.cwd.join("cat.png"), png(4, 4, 1)).unwrap();
        std::fs::write(roots.cwd.join("dog.png"), png(4, 4, 2)).unwrap();
        std::fs::write(roots.cwd.join("notes.txt"), "not an image").unwrap();
        std::fs::write(dir.path().join("secret.png"), png(4, 4, 3)).unwrap();
        (dir, roots)
    }

    fn marks(text: &str) -> Vec<usize> {
        text.chars().filter_map(mark_index).collect()
    }

    #[test]
    fn markdown_images_of_local_files_become_attachments_where_they_stand() {
        let (dir, roots) = setup();
        let abs = roots.cwd.join("dog.png").display().to_string();
        let text = format!(
            "猫です: ![白い猫](cat.png)\n\n犬も ![](<{abs}>) どうぞ。\nもう一度 ![猫](file://{}/cat.png)",
            roots.cwd.display()
        );
        let r = prepare(&text, &[], &roots, Lang::En);
        let names: Vec<&str> = r.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            ["cat.png", "dog.png"],
            "the same file is attached once"
        );
        assert_eq!(
            unmark(&r.text),
            "猫です: 白い猫\n\n犬も  どうぞ。\nもう一度 猫",
            "alt text instead of the local path"
        );
        assert_eq!(marks(&r.text), [0, 1, 0]);
        assert!(!r.text.contains(&dir.path().display().to_string()));
        assert_eq!(r.images[0].data, png(4, 4, 1));
    }
    #[test]
    fn public_attaches_allowed_markdown_images_and_generated_images_without_expanding_embeds() {
        let (_dir, roots) = setup();
        let generated = roots.outputs.join("generated.png");
        std::fs::write(&generated, png(4, 4, 4)).unwrap();
        let text = format!(
            "![relative](cat.png) ![absolute]({}/dog.png) ![url](file://{}/cat.png) ![[{}]]",
            roots.cwd.display(),
            roots.cwd.display(),
            roots.cwd.join("notes.txt").display()
        );
        let r = prepare_public(&text, &[generated], &roots, Lang::En);
        assert_eq!(r.images.len(), 3);
        assert_eq!(marks(&r.text), [0, 1, 0, 2]);
        assert!(
            unmark(&r.text).contains(&format!("![[{}]]", roots.cwd.join("notes.txt").display()))
        );
        assert_eq!(r.images[0].data, png(4, 4, 1));
        assert_eq!(r.images[1].data, png(4, 4, 2));
        assert_eq!(r.images[2].data, png(4, 4, 4));
    }

    #[test]
    fn public_rejects_disallowed_files_and_urls() {
        let (dir, roots) = setup();
        if ioti_platform::fs::symlinks_allowed(dir.path()) {
            ioti_platform::fs::symlink(dir.path().join("secret.png"), roots.cwd.join("link.png"))
                .unwrap();
        }
        let text = format!(
            "![absolute]({}) ![parent](../../secret.png) ![link](link.png) ![url](https://example.com/cat.png)",
            dir.path().join("secret.png").display()
        );
        let r = prepare_public(&text, &[], &roots, Lang::En);
        assert!(r.images.is_empty());
        assert_eq!(r.text, text);
    }

    #[test]
    fn public_with_no_allowed_roots_attaches_nothing() {
        let (_dir, mut roots) = setup();
        roots.allowed.clear();
        let generated = roots.outputs.join("generated.png");
        std::fs::write(&generated, png(4, 4, 4)).unwrap();
        let text = "![cat](cat.png) ![[notes.txt]]";
        let r = prepare_public(text, &[generated], &roots, Lang::En);
        assert!(r.images.is_empty());
        assert_eq!(r.text, text);
    }

    #[test]
    fn code_urls_and_files_the_bot_may_not_read_stay_as_text() {
        let (dir, roots) = setup();
        let secret = dir.path().join("secret.png").display().to_string();
        let text = format!(
            "```md\n![a](cat.png)\n```\n`![b](cat.png)` ![c](https://example.com/x.png) ![d](missing.png) \
             ![f]({secret}) ![g](../../secret.png)"
        );
        let r = prepare(&text, &[], &roots, Lang::En);
        assert!(r.images.is_empty(), "{:?}", r.images.len());
        assert_eq!(r.text, text);
    }

    /// A minimal RIFF WAVE header with `seed` as its only data byte.
    fn wav(seed: u8) -> Vec<u8> {
        let mut out = b"RIFF\x05\0\0\0WAVE".to_vec();
        out.push(seed);
        out
    }

    #[test]
    fn allowed_wav_files_become_attachments_in_both_replies() {
        let (dir, roots) = setup();
        std::fs::write(roots.cwd.join("voice.wav"), wav(1)).unwrap();
        std::fs::write(roots.cwd.join("fake.wav"), "not audio").unwrap();
        std::fs::write(dir.path().join("secret.wav"), wav(2)).unwrap();
        let text = format!(
            "![声](voice.wav) ![偽](fake.wav) ![秘密]({}) ![親](../../secret.wav)",
            dir.path().join("secret.wav").display()
        );
        for r in [
            prepare(&text, &[], &roots, Lang::En),
            prepare_public(&text, &[], &roots, Lang::En),
        ] {
            let names: Vec<&str> = r.images.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(
                names,
                ["voice.wav", "fake.wav"],
                "a fake WAV goes as a plain file"
            );
            assert_eq!(r.images[0].data, wav(1));
            assert_eq!(marks(&r.text), [0, 1]);
            assert!(unmark(&r.text).contains("![秘密]("));
        }
    }

    #[test]
    fn files_of_any_type_become_attachments_in_both_replies() {
        let (dir, roots) = setup();
        std::fs::write(roots.cwd.join("page.html"), "<p>page</p>").unwrap();
        std::fs::write(roots.cwd.join("README"), "readme").unwrap();
        std::fs::write(roots.cwd.join("voice"), wav(3)).unwrap();
        std::fs::write(roots.cwd.join("odd.t-x~t"), "odd").unwrap();
        std::fs::write(roots.cwd.join("pic.txt"), png(4, 4, 5)).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "secret").unwrap();
        let secret = dir.path().join("secret.txt").display().to_string();
        let text = format!(
            "![メモ](notes.txt) ![頁](page.html) ![読](README) ![声](voice) ![変](odd.t-x~t) ![絵](pic.txt) \
             ![秘密]({secret}) ![親](../../secret.txt) ![url](https://example.com/notes.txt)"
        );
        for r in [
            prepare(&text, &[], &roots, Lang::En),
            prepare_public(&text, &[], &roots, Lang::En),
        ] {
            let names: Vec<&str> = r.images.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(
                names,
                [
                    "notes.txt",
                    "page.html",
                    "README.bin",
                    "voice.wav",
                    "odd.txt",
                    "pic.png"
                ]
            );
            assert_eq!(r.images[0].data, b"not an image");
            assert_eq!(marks(&r.text), [0, 1, 2, 3, 4, 5]);
            let shown = unmark(&r.text);
            assert!(shown.starts_with("メモ 頁 読 声 変 絵 "), "{shown}");
            assert!(shown.contains(&format!("![秘密]({secret})")));
            assert!(shown.contains("![親](../../secret.txt)"));
            assert!(shown.contains("![url](https://example.com/notes.txt)"));
        }
    }

    fn generate_result(paths: &[&Path], copy: &Path, is_error: bool) -> Message {
        let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        Message::ToolResult {
            tool_call_id: "c".into(),
            tool_name: crate::tools::image::NAME.into(),
            content: vec![Content::Text {
                text: format!(
                    "Generated 2 images with test/img:\n{}\nCopies:\n{}",
                    list.join("\n"),
                    copy.display()
                ),
            }],
            is_error,
            timestamp: 0,
        }
    }

    #[test]
    fn images_generated_in_the_turn_are_found_in_the_tool_results() {
        // Absolute on every system (`/data/...` is not on Windows).
        let dir = tempfile::tempdir().unwrap();
        let out = &dir.path().join("tool-outputs").join("7");
        let copy = &dir.path().join("work").join("image-1.png");
        let (a, b) = (out.join("image-1-1.png"), out.join("image-1-2.webp"));
        let other = Message::ToolResult {
            tool_call_id: "d".into(),
            tool_name: "bash".into(),
            content: vec![Content::Text {
                text: out.join("x.png").display().to_string(),
            }],
            is_error: false,
            timestamp: 0,
        };
        let turn = [
            generate_result(&[&a, &b], copy, false),
            generate_result(&[&out.join("failed.png")], copy, true),
            other,
        ];
        assert_eq!(
            generated(&turn, out),
            [a, b],
            "copies, errors and other tools are not"
        );
    }

    #[test]
    fn attachment_names_are_plain_and_unique() {
        let (_dir, roots) = setup();
        std::fs::write(roots.cwd.join("猫 写真.png"), png(4, 4, 9)).unwrap();
        std::fs::create_dir_all(roots.cwd.join("b")).unwrap();
        std::fs::write(roots.cwd.join("b/cat.png"), png(4, 4, 10)).unwrap();
        let r = prepare(
            "![](<猫 写真.png>) ![](cat.png) ![](b/cat.png)",
            &[],
            &roots,
            Lang::En,
        );
        let names: Vec<&str> = r.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["image.png", "cat.png", "cat-2.png"]);
    }

    #[test]
    fn local_html_links_become_attachments_beside_images() {
        let (dir, roots) = setup();
        let page = "<html><body>report</body></html>";
        std::fs::write(roots.outputs.join("report 1.HTML"), page).unwrap();
        std::fs::write(roots.cwd.join("same.html"), page).unwrap();
        std::fs::write(roots.cwd.join("b.html"), "<p>b</p>").unwrap();
        std::fs::write(roots.cwd.join("a.md"), "# a").unwrap();
        std::fs::write(dir.path().join("secret.html"), "<p>s</p>").unwrap();
        let report = roots.outputs.join("report 1.HTML").display().to_string();
        let url = format!(
            "file://{}",
            urlencoding::encode(&report).replace("%2F", "/")
        );
        let rest = format!(
            "`[c](b.html)` [w](https://example.com/a.html) [m](a.md) [s]({})",
            dir.path().join("secret.html").display()
        );
        let text = format!(
            "![猫](cat.png) と [報告](<{report}>) と [](b.html)\n[再掲]({url}) [同じ](same.html) {report}\n{rest}"
        );
        let r = prepare(&text, &[], &roots, Lang::En);
        let names: Vec<&str> = r.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["cat.png", "report_1.HTML", "b.html"]);
        assert_eq!(r.images[1].data, page.as_bytes());
        assert_eq!(marks(&r.text), [0, 1, 2, 1, 1]);
        assert_eq!(
            unmark(&r.text),
            format!("猫 と 報告 と b.html\n再掲 同じ report 1.HTML\n{rest}")
        );
    }

    #[test]
    fn public_keeps_local_html_links_as_text() {
        let (_dir, roots) = setup();
        std::fs::write(roots.cwd.join("b.html"), "<p>b</p>").unwrap();
        let text = format!("[b](b.html) [abs]({}/b.html)", roots.cwd.display());
        let r = prepare_public(&text, &[], &roots, Lang::En);
        assert!(r.images.is_empty());
        assert_eq!(r.text, text);
    }
}
