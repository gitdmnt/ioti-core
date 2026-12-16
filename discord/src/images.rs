//! Discord's limits on a reply's attachments: how many go with one message and how large they may be (`fit`
//! re-encodes a large image just before it is sent), and how the marked text of a reply (`reply::prepare`) is
//! split into messages, each with the images it shows (`parts`).

use std::collections::HashSet;

use crate::split;
use ioti_core::platform::File;
use ioti_core::reply::{image_ext_of, mark_index, unmark};

/// Discord takes at most this many attachments per message.
pub const PER_MESSAGE: usize = 10;
/// Discord's upload limit is 10 MiB per file for bots without boosts; larger images are re-encoded.
pub const MAX_FILE: usize = 8 << 20;
/// Attachments of one message stay under this in total (the request must fit too).
pub const MAX_MESSAGE: usize = 9 << 20;

/// The image as Discord takes it: as it is when it fits `max`, else resized and re-encoded (PNG or JPEG).
/// Returns the bytes and their extension; `None` when it cannot be made to fit.
pub fn fit(data: Vec<u8>, max: usize) -> Option<(Vec<u8>, &'static str)> {
    if data.len() <= max {
        let mime = ioti_router::sniff_image(&data)?;
        return Some((data, image_ext_of(mime)));
    }
    let img = ioti_web::fetch::binary::resize_image(&data, max)?;
    (img.buffer.len() <= max).then(|| (img.buffer, image_ext_of(&img.mime_type)))
}

/// The reply's files as Discord takes them, in their order (the marks point at them): an image re-encoded to fit
/// `MAX_FILE`, its name taking the new format's extension, None for one that cannot be made to fit. Other files
/// (an embed's text) go as they are.
pub fn fitted(files: Vec<File>) -> Vec<Option<File>> {
    files
        .into_iter()
        .map(|f| {
            if ioti_router::sniff_image(&f.data).is_none() {
                return Some(f);
            }
            let (data, ext) = fit(f.data, MAX_FILE)?;
            let stem = std::path::Path::new(&f.name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("image");
            Some(File {
                name: format!("{stem}.{ext}"),
                data,
            })
        })
        .collect()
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
    use ioti_core::i18n::Lang;
    use ioti_core::reply::{Roots, prepare, prepare_public};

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
    fn html_and_wav_files_pass_fitting_unchanged() {
        let html = File {
            name: "report.html".into(),
            data: b"<p>r</p>".to_vec(),
        };
        assert_eq!(fitted(vec![html.clone()]), [Some(html)]);
        let wav = File {
            name: "voice.wav".into(),
            data: b"RIFF\x04\0\0\0WAVE".to_vec(),
        };
        assert_eq!(fitted(vec![wav.clone()]), [Some(wav)]);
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

    /// A channel reply outside the bot's directory leaves embeds as written and attaches only the generated image.
    #[test]
    fn a_public_reply_expands_no_embed_and_attaches_no_local_image() {
        let (dir, roots) = setup();
        let hosts = dir.path().join("hosts").display().to_string();
        let line = "127.0.0.1 localhost";
        std::fs::write(&hosts, format!("{line}\n")).unwrap();
        let made = roots.outputs.join("gen.png");
        std::fs::write(&made, png(4, 4, 9)).unwrap();
        let notes = roots.cwd.join("notes.txt").display().to_string();
        let text = format!(
            "これです\n![[{hosts}]]\n![[{notes}]]\n猫 ![白い猫](cat.png) と ![犬]({})",
            roots.cwd.join("dog.png").display()
        );
        let channel = Roots::new(
            roots.cwd.clone(),
            roots.outputs.clone(),
            vec![roots.outputs.clone()],
        );
        let r = prepare_public(&text, std::slice::from_ref(&made), &channel, Lang::Ja);
        assert_eq!(r.images.len(), 1, "only the generated image");
        assert_eq!(r.images[0].data, png(4, 4, 9));
        let shown = unmark(&r.text);
        assert!(!shown.contains(line), "{shown}");
        assert!(!shown.contains("not an image"));
        assert!(shown.starts_with(&text), "{shown}");
        assert_eq!(parts(&r.text, split::LIMIT).last().unwrap().images, [0]);

        // The same text in the main conversation shows the files.
        let main = prepare(&text, &[], &roots, Lang::Ja);
        assert!(unmark(&main.text).contains(line));
        assert_eq!(main.images.len(), 2);
    }
}
