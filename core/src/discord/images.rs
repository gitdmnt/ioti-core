//! Images in a Discord reply, sent as attachments of the message part that shows them.
//!
//! A reply shows an image when the final text has a Markdown image of a local file (`![alt](path)`, the
//! path absolute, relative to the bot's working directory, or a `file://` URL), or when `image_generate`
//! saved it during the turn (the images the app shows under that tool block). Only image files in the
//! bot's working directory or its thread's tool outputs are sent, the same files its file tools can read.
//!
//! Files the reply embeds (`![[path]]`) are expanded first (`embeds`); a long one is attached like an
//! image, with a mark where the embed stood.
//!
//! A reply in a channel (`prepare_public`, design-multi-speaker 5.3) sends neither: whoever talks there could
//! ask the bot to embed `~/.ssh/id_ed25519` or show a file of its working directory. Its embeds and Markdown
//! images stay as written, and only the images `image_generate` made in the turn are attached.
//!
//! The text keeps a mark (one private-use character) where each image goes: the Markdown image becomes
//! its alt text, a bare path of an attached image becomes the file name, and a generated image the text
//! does not mention goes after the text. The reply is split as usual; each image goes with the first part
//! holding its mark, and the marks are removed before sending.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use ioti_router::{Content, Message};
use regex::Regex;
use sha2::Digest as _;

use super::{embeds, split};
use crate::i18n::Lang;

/// Discord takes at most this many attachments per message.
pub const PER_MESSAGE: usize = 10;
/// Discord's upload limit is 10 MiB per file for bots without boosts; larger images are re-encoded.
pub const MAX_FILE: usize = 8 << 20;
/// Attachments of one message stay under this in total (the request must fit too).
pub const MAX_MESSAGE: usize = 9 << 20;
/// At most this many images per reply; further ones stay as text.
pub const MAX_IMAGES: usize = 20;
/// Files larger than this are not read.
const MAX_SOURCE: u64 = 64 << 20;
/// The first mark (Supplementary Private Use Area-A): image `i` is `MARK + i`.
const MARK: u32 = 0xF0000;

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    /// The attachment's file name: ASCII, with the extension of its format, unique in the reply.
    pub name: String,
    pub data: Vec<u8>,
}

/// A reply ready to send: the text with marks, and the images they point to.
#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    pub images: Vec<Image>,
}

/// Where image files may come from: the bot's working directory and its thread's tool outputs.
pub struct Roots {
    pub cwd: PathBuf,
    pub outputs: PathBuf,
}

impl Roots {
    fn allows(&self, real: &Path) -> bool {
        [&self.cwd, &self.outputs]
            .iter()
            .any(|r| r.canonicalize().is_ok_and(|r| real.starts_with(r)))
    }

    /// The real path of `path` (absolute, `file://`, or relative to the working directory).
    fn resolve(&self, path: &str) -> Option<PathBuf> {
        let path = path.trim();
        let p = if let Some(rest) = path.strip_prefix("file://") {
            PathBuf::from(urlencoding::decode(rest).ok()?.into_owned())
        } else if has_scheme(path) {
            return None;
        } else if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            self.cwd.join(path)
        };
        let real = p.canonicalize().ok()?;
        (real.is_file() && self.allows(&real)).then_some(real)
    }
}

/// `https:`, `data:`, ... (a Windows drive letter would be one letter; not a concern on the Mac).
fn has_scheme(s: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]+:").unwrap());
    RE.is_match(s)
}

fn mark(i: usize) -> char {
    char::from_u32(MARK + i as u32).unwrap()
}

fn mark_index(c: char) -> Option<usize> {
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

/// Paths of the images `image_generate` saved during the turn (the tool-outputs copies, as the transcript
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

struct Collect<'a> {
    roots: &'a Roots,
    images: Vec<Image>,
    /// Per image: its real path and content hash, to attach each once.
    keys: Vec<(PathBuf, [u8; 32])>,
    names: HashSet<String>,
}

impl Collect<'_> {
    /// The index of the image at `real`, reading it the first time.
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
        ioti_router::sniff_image(&data)?;
        let hash: [u8; 32] = sha2::Sha256::digest(&data).into();
        if let Some(i) = self.keys.iter().position(|(_, h)| *h == hash) {
            return Some(i);
        }
        let (data, ext) = fit(data, MAX_FILE)?;
        let stem = real.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
        let name = self.unique_name(stem, ext, "image");
        self.keys.push((real.to_path_buf(), hash));
        self.images.push(Image { name, data });
        Some(self.images.len() - 1)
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
        let p = Path::new(name);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("txt");
        let ext: String = ext.chars().filter(char::is_ascii_alphanumeric).collect();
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

/// Takes the images out of the final text and expands the files it embeds (see the module docs and
/// `embeds`). Reads files: call off the async runtime.
pub fn prepare(text: &str, generated: &[PathBuf], roots: &Roots, lang: Lang) -> Reply {
    build(text, generated, roots, lang, false)
}

/// `prepare` for a reply in a channel: no embed is expanded and no local image attached, only the images
/// `image_generate` saved during the turn (`generated`).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the channel replies of P7 send through it")
)]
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
            (None, None) if public => {
                out.push_str(line);
                continue;
            }
            (None, None) => {}
        }
        let mut last = 0;
        for m in MD_IMAGE.captures_iter(line) {
            let whole = m.get(0).unwrap();
            // Inside an inline code span: shown as code, not as an image.
            if line[..whole.start()].matches('`').count() % 2 == 1 {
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
            let Some(i) = real.and_then(|real| c.add(&real)) else {
                continue;
            };
            written.push((path.to_string(), i));
            out.push_str(&line[last..whole.start()]);
            out.push(mark(i));
            out.push_str(m[1].trim());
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
    written.retain(|(p, _)| p.starts_with('/') || p.starts_with("file://"));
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

/// The image as Discord takes it: as it is when it fits `max`, else resized and re-encoded (PNG or JPEG).
/// Returns the bytes and their extension; `None` when it cannot be made to fit.
pub fn fit(data: Vec<u8>, max: usize) -> Option<(Vec<u8>, &'static str)> {
    let ext = |mime: &str| match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    if data.len() <= max {
        let mime = ioti_router::sniff_image(&data)?;
        return Some((data, ext(mime)));
    }
    let img = ioti_web::fetch::binary::resize_image(&data, max)?;
    (img.buffer.len() <= max).then(|| (img.buffer, ext(&img.mime_type)))
}

/// One Discord message of a reply: its text (may be empty when it only carries images) and the indices
/// of the images it carries.
#[derive(Debug, PartialEq)]
pub struct Part {
    pub content: String,
    pub images: Vec<usize>,
}

/// Splits the marked text into messages of at most `limit` characters; each image goes with the first
/// part that marks it. A line left with only marks is dropped.
pub fn parts(text: &str, limit: usize) -> Vec<Part> {
    let mut given = HashSet::new();
    split::split(text, limit)
        .into_iter()
        .map(|p| {
            let mut images = Vec::new();
            let mut lines = Vec::new();
            for line in p.split('\n') {
                let marks: Vec<usize> = line.chars().filter_map(mark_index).collect();
                for i in marks.iter().copied() {
                    if given.insert(i) {
                        images.push(i);
                    }
                }
                let clean = unmark(line);
                if marks.is_empty() || !clean.trim().is_empty() {
                    lines.push(clean);
                }
            }
            Part {
                content: lines.join("\n").trim_end().to_string(),
                images,
            }
        })
        .filter(|p| !p.content.trim().is_empty() || !p.images.is_empty())
        .collect()
}

/// Groups attachments (by their sizes, in order) into messages: at most `PER_MESSAGE` each and at most
/// `MAX_MESSAGE` bytes together (a single image is at most `MAX_FILE`, so it always fits alone).
pub fn batches(sizes: &[usize]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    let mut total = 0;
    for (i, &n) in sizes.iter().enumerate() {
        match out.last_mut() {
            Some(b) if b.len() < PER_MESSAGE && total + n <= MAX_MESSAGE => {
                b.push(i);
                total += n;
            }
            _ => {
                out.push(vec![i]);
                total = n;
            }
        }
    }
    out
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
        let roots = Roots {
            cwd: dir.path().join("bots/1"),
            outputs: dir.path().join("tool-outputs/7"),
        };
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
    fn encoded_markdown_paths_attach_images_and_keep_root_restrictions() {
        let (dir, roots) = setup();
        let spaced = roots.cwd.join("Application Support");
        std::fs::create_dir_all(&spaced).unwrap();
        std::fs::write(spaced.join("a#b%c.png"), png(4, 4, 4)).unwrap();
        let path = spaced.join("a#b%c.png").display().to_string();
        let encoded = path
            .replace(' ', "%20")
            .replace('#', "%23")
            .replace('%', "%25");
        let encoded = encoded.replace("%2520", "%20").replace("%2523", "%23");
        let secret = dir.path().join("secret.png").display().to_string();
        let text = format!(
            "2枚できたよ\n\n![1枚目]({encoded})\n\n![2枚目](file://{encoded})\n![秘密]({secret})"
        );
        let r = prepare(&text, &[], &roots, Lang::En);
        assert_eq!(r.images.len(), 1);
        assert_eq!(r.images[0].data, png(4, 4, 4));
        assert_eq!(marks(&r.text), [0, 0]);
        assert_eq!(parts(&r.text, split::LIMIT)[0].images, [0]);
        assert!(unmark(&r.text).contains(&format!("![秘密]({secret})")));
    }

    #[test]
    fn code_urls_and_files_the_bot_may_not_read_stay_as_text() {
        let (dir, roots) = setup();
        let secret = dir.path().join("secret.png").display().to_string();
        let text = format!(
            "```md\n![a](cat.png)\n```\n`![b](cat.png)` ![c](https://example.com/x.png) ![d](missing.png) \
             ![e](notes.txt) ![f]({secret}) ![g](../../secret.png)"
        );
        let r = prepare(&text, &[], &roots, Lang::En);
        assert!(r.images.is_empty(), "{:?}", r.images.len());
        assert_eq!(r.text, text);
    }

    fn generate_result(paths: &[&Path], is_error: bool) -> Message {
        let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        Message::ToolResult {
            tool_call_id: "c".into(),
            tool_name: crate::tools::image::NAME.into(),
            content: vec![Content::Text {
                text: format!(
                    "Generated 2 images with test/img:\n{}\nCopies:\n/work/out/image-1.png",
                    list.join("\n")
                ),
            }],
            is_error,
            timestamp: 0,
        }
    }

    #[test]
    fn images_generated_in_the_turn_are_found_in_the_tool_results() {
        let out = Path::new("/data/tool-outputs/7");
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
            generate_result(&[&a, &b], false),
            generate_result(&[&out.join("failed.png")], true),
            other,
        ];
        assert_eq!(
            generated(&turn, out),
            [a, b],
            "copies, errors and other tools are not"
        );
    }

    #[test]
    fn generated_images_go_where_the_text_names_them_or_after_it() {
        let (_dir, roots) = setup();
        let (a, b) = (
            roots.outputs.join("image-9-1.png"),
            roots.outputs.join("image-9-2.png"),
        );
        std::fs::write(&a, png(8, 8, 5)).unwrap();
        std::fs::write(&b, png(8, 8, 6)).unwrap();
        let text = format!(
            "1枚目は {} に保存しました。\n\n気に入りましたか？",
            a.display()
        );
        let r = prepare(&text, &[a.clone(), b.clone()], &roots, Lang::En);
        assert_eq!(r.images.len(), 2);
        assert_eq!(
            unmark(&r.text),
            "1枚目は image-9-1.png に保存しました。\n\n気に入りましたか？\n"
        );
        let parts = parts(&r.text, split::LIMIT);
        assert_eq!(
            parts,
            [Part {
                content: "1枚目は image-9-1.png に保存しました。\n\n気に入りましたか？".into(),
                images: vec![0, 1],
            }]
        );
        // Linked as a Markdown image too (or a copy with the same bytes): still attached once.
        std::fs::copy(&a, roots.cwd.join("copy.png")).unwrap();
        let r = prepare("![できた](copy.png)", &[a, b], &roots, Lang::En);
        assert_eq!(r.images.len(), 2);
        assert_eq!(marks(&r.text), [0, 1]);
        assert_eq!(unmark(&r.text), "できた\n");
    }

    #[test]
    fn a_reply_with_only_images_is_sent_without_text() {
        let (_dir, roots) = setup();
        let a = roots.outputs.join("image-1-1.png");
        std::fs::write(&a, png(8, 8, 5)).unwrap();
        let r = prepare("", &[a], &roots, Lang::En);
        assert_eq!(
            parts(&r.text, split::LIMIT),
            [Part {
                content: String::new(),
                images: vec![0]
            }]
        );
        let r = prepare("![](cat.png)", &[], &roots, Lang::En);
        assert_eq!(
            parts(&r.text, split::LIMIT),
            [Part {
                content: String::new(),
                images: vec![0]
            }],
            "a line left with only the image is dropped"
        );
    }

    #[test]
    fn each_image_goes_with_the_part_that_shows_it() {
        let (_dir, roots) = setup();
        let filler = |n: usize| {
            (0..n)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let text = format!(
            "{}\n![cat](cat.png)\n{}\n![dog](dog.png)\n![cat again](cat.png)",
            filler(30),
            filler(30)
        );
        let r = prepare(&text, &[], &roots, Lang::En);
        let parts = parts(&r.text, 200);
        assert!(parts.len() > 2);
        let with: Vec<(usize, &Vec<usize>)> = (parts.iter().enumerate())
            .filter(|(_, p)| !p.images.is_empty())
            .map(|(i, p)| (i, &p.images))
            .collect();
        assert_eq!(with.len(), 2, "{parts:?}");
        assert!(parts[with[0].0].content.contains("cat"));
        assert_eq!(with[0].1, &vec![0]);
        assert!(parts[with[1].0].content.contains("dog"));
        assert_eq!(with[1].1, &vec![1], "cat is not sent twice");
        assert!(parts.iter().all(|p| marks(&p.content).is_empty()));
        assert!(parts.iter().all(|p| p.content.chars().count() <= 200));
    }

    #[test]
    fn attachments_are_batched_by_count_and_size() {
        assert_eq!(batches(&[]), Vec::<Vec<usize>>::new());
        assert_eq!(
            batches(&[1; 12]),
            [(0..10).collect::<Vec<_>>(), vec![10, 11]]
        );
        let big = MAX_FILE;
        assert_eq!(batches(&[big, 1, big, big]), [vec![0, 1], vec![2], vec![3]]);
    }

    #[test]
    fn large_images_are_re_encoded_to_fit() {
        let small = png(16, 16, 1);
        assert_eq!(fit(small.clone(), 1 << 20), Some((small, "png")));
        let big = png(1200, 900, 3);
        let max = big.len() / 3;
        let (data, ext) = fit(big, max).unwrap();
        assert!(data.len() <= max, "{} > {max}", data.len());
        assert_eq!(
            ioti_router::sniff_image(&data),
            Some(if ext == "jpg" {
                "image/jpeg"
            } else {
                "image/png"
            })
        );
        assert_eq!(fit(b"not an image".to_vec(), 4), None);
    }

    #[test]
    fn embedded_files_arrive_as_code_blocks_or_attachments() {
        let (dir, roots) = setup();
        let short = dir.path().join("short.py");
        let long = dir.path().join("メモ.md");
        std::fs::write(&short, "print(1)\nprint(2)\n").unwrap();
        std::fs::write(&long, "- item\n".repeat(400)).unwrap();
        let text = format!(
            "短い方:\n![[{}#L2]]\n長い方:\n![[{}]]\n![](cat.png)",
            short.display(),
            long.display()
        );
        let r = prepare(&text, &[], &roots, Lang::Ja);
        let names: Vec<&str> = r.images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["file.md", "cat.png"]);
        assert_eq!(r.images[0].data, "- item\n".repeat(400).into_bytes());
        let parts = parts(&r.text, split::LIMIT);
        assert_eq!(parts.len(), 1);
        assert_eq!(
            parts[0].content, "短い方:\n```py\nprint(2)\n```\n長い方:",
            "the code block where the embed stood, the attachments' lines dropped"
        );
        assert_eq!(parts[0].images, [0, 1]);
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

    /// A reply in a channel shows no file: `![[/etc/hosts]]` stays as written, a local image is not attached, and
    /// only the image `image_generate` made goes out (design-multi-speaker 5.3).
    #[test]
    fn a_public_reply_expands_no_embed_and_attaches_no_local_image() {
        let (_dir, roots) = setup();
        let hosts = std::fs::read_to_string("/etc/hosts").unwrap();
        let line = hosts
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap()
            .to_string();
        let made = roots.outputs.join("gen.png");
        std::fs::write(&made, png(4, 4, 9)).unwrap();
        let notes = roots.cwd.join("notes.txt").display().to_string();
        let text = format!(
            "これです\n![[/etc/hosts]]\n![[{notes}]]\n猫 ![白い猫](cat.png) と ![犬]({})",
            roots.cwd.join("dog.png").display()
        );
        let r = prepare_public(&text, std::slice::from_ref(&made), &roots, Lang::Ja);
        assert_eq!(r.images.len(), 1, "only the generated image");
        assert_eq!(r.images[0].data, png(4, 4, 9));
        let shown = unmark(&r.text);
        assert!(!shown.contains(&line), "{shown}");
        assert!(!shown.contains("not an image"));
        assert!(shown.starts_with(&text), "{shown}");
        assert_eq!(parts(&r.text, split::LIMIT).last().unwrap().images, [0]);

        // The same text in the main conversation shows the files.
        let main = prepare(&text, &[], &roots, Lang::Ja);
        assert!(unmark(&main.text).contains(&line));
        assert_eq!(main.images.len(), 2);
    }
}
