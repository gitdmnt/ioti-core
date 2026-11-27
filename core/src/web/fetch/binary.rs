//! Binary payloads of the fetch pipeline (omp `tools/fetch.ts` `tryRenderBinaryPayload` and the
//! inline-image path): notebooks as editable cells, SQLite table lists, archive root listings,
//! and images resized for inline display.

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::LazyLock;

use image::{DynamicImage, GenericImageView, ImageFormat, imageops::FilterType};
use regex::Regex;

use super::format_bytes;
use crate::web::markit::CONVERTIBLE_EXTENSIONS;

pub const CONVERTIBLE_MIMES: [&str; 5] = [
    "application/pdf",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/epub+zip",
];
const NOTEBOOK_MIMES: [&str; 1] = ["application/x-ipynb+json"];
const SQLITE_MIMES: [&str; 4] = [
    "application/vnd.sqlite3",
    "application/x-sqlite3",
    "application/sqlite3",
    "application/sqlite",
];
const SQLITE_EXTENSIONS: [&str; 4] = [".sqlite", ".sqlite3", ".db", ".db3"];
const ARCHIVE_MIMES: [&str; 6] = [
    "application/zip",
    "application/x-zip-compressed",
    "application/x-tar",
    "application/tar",
    "application/gzip",
    "application/x-gzip",
];
const ARCHIVE_EXTENSIONS: [&str; 5] = [".zip", ".tar", ".tar.gz", ".tgz", ".gz"];
pub const SUPPORTED_INLINE_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// Generic MIME types servers use for downloads whose real type only the URL extension tells.
pub const GENERIC_BINARY_MIMES: [&str; 3] = [
    "application/octet-stream",
    "binary/octet-stream",
    "application/x-download",
];

pub const MAX_INLINE_IMAGE_SOURCE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_INLINE_IMAGE_OUTPUT_BYTES: usize = 300 * 1024;
pub const URL_ARCHIVE_LIST_LIMIT: usize = 500;
pub const URL_SQLITE_LIST_LIMIT: usize = 500;
const BINARY_SAMPLE_CHARS: usize = 4096;

pub fn is_convertible_extension(ext: &str) -> bool {
    CONVERTIBLE_EXTENSIONS.contains(&ext)
}

/// Content types whose payload the pipeline always re-fetches as bytes, so the first body read is skipped.
pub fn should_skip_body_download(content_type: &str) -> bool {
    CONVERTIBLE_MIMES.contains(&content_type)
        || NOTEBOOK_MIMES.contains(&content_type)
        || SQLITE_MIMES.contains(&content_type)
        || ARCHIVE_MIMES.contains(&content_type)
        || SUPPORTED_INLINE_IMAGE_MIME_TYPES.contains(&content_type)
}

/// `should_skip_body_download`, plus generic download types (the request URL names a convertible document).
pub fn should_skip_body_download_or_generic(content_type: &str) -> bool {
    should_skip_body_download(content_type) || GENERIC_BINARY_MIMES.contains(&content_type)
}

/// Node `path.extname` of a file name, lowercased; `.tar.gz` kept whole.
pub fn filename_extension_hint(filename: &str) -> String {
    let lower = filename.to_lowercase();
    if lower.ends_with(".tar.gz") {
        return ".tar.gz".into();
    }
    let trimmed = lower.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or("");
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_string(),
        _ => String::new(),
    }
}

/// Extension from the Content-Disposition filename, else from the URL path; empty when neither has one.
pub fn get_extension_hint(url: &str, content_disposition: Option<&str>) -> String {
    static FILENAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)filename[*]?=["']?([^"';\n]+)"#).unwrap());
    if let Some(cd) = content_disposition
        && let Some(c) = FILENAME.captures(cd)
    {
        let ext = filename_extension_hint(&c[1]);
        if !ext.is_empty() {
            return ext;
        }
    }
    url::Url::parse(url)
        .map(|u| filename_extension_hint(u.path()))
        .unwrap_or_default()
}

pub fn is_convertible(mime: &str, extension_hint: &str) -> bool {
    CONVERTIBLE_MIMES.contains(&mime) || is_convertible_extension(extension_hint)
}

pub fn resolve_image_mime_type(mime: &str, extension_hint: &str) -> Option<String> {
    if mime.starts_with("image/") {
        return Some(mime.to_string());
    }
    let use_hint = mime.is_empty()
        || mime == "application/octet-stream"
        || mime == "binary/octet-stream"
        || mime == "unknown";
    if !use_hint {
        return None;
    }
    match extension_hint {
        ".png" => Some("image/png".into()),
        ".jpg" | ".jpeg" => Some("image/jpeg".into()),
        ".gif" => Some("image/gif".into()),
        ".webp" => Some("image/webp".into()),
        _ => None,
    }
}

pub fn is_notebook_hint(mime: &str, ext: &str) -> bool {
    NOTEBOOK_MIMES.contains(&mime) || ext == ".ipynb"
}

pub fn is_sqlite_hint(mime: &str, ext: &str) -> bool {
    SQLITE_MIMES.contains(&mime) || SQLITE_EXTENSIONS.contains(&ext)
}

pub fn is_archive_hint(mime: &str, ext: &str) -> bool {
    ARCHIVE_MIMES.contains(&mime) || ARCHIVE_EXTENSIONS.contains(&ext)
}

/// A NUL, or more than 1% replacement characters (at least three), in the first 4096 chars.
pub fn sample_looks_binary(text: &str) -> bool {
    let mut replacements = 0usize;
    let mut sampled = 0usize;
    for c in text.chars().take(BINARY_SAMPLE_CHARS) {
        sampled += 1;
        if c == '\0' {
            return true;
        }
        if c == '\u{FFFD}' {
            replacements += 1;
        }
    }
    sampled > 0 && replacements >= 3 && replacements as f64 / sampled as f64 > 0.01
}

pub fn binary_content_type(mime: &str) -> String {
    if mime.is_empty() {
        "application/octet-stream".into()
    } else {
        mime.to_string()
    }
}

pub fn build_binary_notice(final_url: &str, mime: &str, byte_length: Option<usize>) -> String {
    let size = byte_length.map_or_else(|| "unknown size".into(), format_bytes);
    format!(
        "[Binary content: {}, {size}] {final_url}",
        binary_content_type(mime)
    )
}

// =============================================================================
// Notebooks
// =============================================================================

/// Notebook JSON → editable cell-marker text (`# %% [code] cell:0` …), source lines that look
/// like a marker escaped with one more `%`.
pub fn notebook_to_editable_text(json: &str, display_path: &str) -> Result<String, String> {
    static MARKER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^# %%+ \[(?:code|markdown|raw)\](?: cell:\d+)?$").unwrap());
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| format!("Invalid JSON in notebook: {display_path}: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| format!("Invalid notebook structure (expected object): {display_path}"))?;
    let cells = obj.get("cells").and_then(|c| c.as_array()).ok_or_else(|| {
        format!("Invalid notebook structure (missing cells array): {display_path}")
    })?;
    let mut blocks: Vec<String> = Vec::with_capacity(cells.len());
    for (i, cell) in cells.iter().enumerate() {
        let kind = cell
            .get("cell_type")
            .and_then(|t| t.as_str())
            .filter(|t| matches!(*t, "code" | "markdown" | "raw"))
            .ok_or_else(|| {
                format!("Invalid notebook cell {i} in {display_path}: unknown cell_type")
            })?;
        let source = match cell.get("source") {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Array(parts)) => {
                parts.iter().filter_map(|p| p.as_str()).collect::<String>()
            }
            _ => String::new(),
        };
        let escaped = source
            .split('\n')
            .map(|line| {
                if MARKER.is_match(line) {
                    format!("# %{}", &line[2..])
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        blocks.push(format!("# %% [{kind}] cell:{i}\n{escaped}"));
    }
    Ok(blocks.join("\n\n"))
}

// =============================================================================
// SQLite
// =============================================================================

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const ROW_COUNT_PROBE_CAP: i64 = 50_000;
const MAX_RENDER_WIDTH: usize = 120;

pub fn looks_like_sqlite(bytes: &[u8]) -> bool {
    bytes.starts_with(SQLITE_MAGIC)
}

fn truncate_to_width(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn list_sqlite_tables(path: &Path) -> rusqlite::Result<String> {
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_millis(3000))?;
    let names: Vec<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name COLLATE NOCASE")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut estimates: HashMap<String, i64> = HashMap::new();
    let has_stat1: bool = db
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)?;
    if has_stat1 {
        let mut stmt = db.prepare("SELECT tbl, stat FROM sqlite_stat1")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows.flatten() {
            let (tbl, Some(stat)) = row else { continue };
            let digits: String = stat
                .trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            let Ok(n) = digits.parse::<i64>() else {
                continue;
            };
            let e = estimates.entry(tbl).or_insert(n);
            *e = (*e).max(n);
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for name in names.iter().take(URL_SQLITE_LIST_LIMIT) {
        // Trust the planner only when it says the table is too large to count cheaply.
        let count = match estimates.get(name) {
            Some(&e) if e > ROW_COUNT_PROBE_CAP => format!("~{e} rows"),
            _ => {
                let quoted = format!("\"{}\"", name.replace('"', "\"\""));
                let sql = format!(
                    "SELECT COUNT(*) FROM (SELECT 1 FROM {quoted} LIMIT {})",
                    ROW_COUNT_PROBE_CAP + 1
                );
                let n: i64 = db.query_row(&sql, [], |r| r.get(0))?;
                if n > ROW_COUNT_PROBE_CAP {
                    format!("{ROW_COUNT_PROBE_CAP}+ rows")
                } else {
                    format!("{n} rows")
                }
            }
        };
        lines.push(truncate_to_width(
            &format!("{name} ({count})").replace('\t', "    "),
            MAX_RENDER_WIDTH,
        ));
    }
    if lines.is_empty() {
        return Ok("(no tables)".into());
    }
    Ok(lines.join("\n"))
}

/// Table list of a SQLite database held in memory (written to a temp file to open it).
pub fn render_sqlite_payload(bytes: &[u8]) -> Result<String, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("omp-url-sqlite-{}-{nanos:x}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("payload.sqlite");
    let result = std::fs::write(&path, bytes)
        .map_err(|e| e.to_string())
        .and_then(|()| list_sqlite_tables(&path).map_err(|e| e.to_string()));
    let _ = std::fs::remove_dir_all(&dir);
    result
}

// =============================================================================
// Archives
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    /// Recognized but not listable here (rar, 7z, bzip2, xz, zstd).
    Other(&'static str),
}

pub fn archive_format_hint(mime: &str, ext: &str) -> Option<ArchiveFormat> {
    if ext == ".zip" || mime == "application/zip" || mime == "application/x-zip-compressed" {
        return Some(ArchiveFormat::Zip);
    }
    if ext == ".tar" || mime == "application/x-tar" || mime == "application/tar" {
        return Some(ArchiveFormat::Tar);
    }
    if matches!(ext, ".tar.gz" | ".tgz" | ".gz")
        || mime == "application/gzip"
        || mime == "application/x-gzip"
    {
        return Some(ArchiveFormat::TarGz);
    }
    None
}

/// Archive format from magic bytes.
pub fn sniff_archive_format(bytes: &[u8]) -> Option<ArchiveFormat> {
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Some(ArchiveFormat::Zip);
    }
    if bytes.starts_with(b"Rar!\x1a\x07") {
        return Some(ArchiveFormat::Other("rar"));
    }
    if bytes.starts_with(b"7z\xbc\xaf\x27\x1c") {
        return Some(ArchiveFormat::Other("7z"));
    }
    if bytes.starts_with(b"\x1f\x8b") {
        return Some(ArchiveFormat::TarGz);
    }
    if bytes.starts_with(b"BZh") {
        return Some(ArchiveFormat::Other("tar.bz2"));
    }
    if bytes.starts_with(b"\xfd7zXZ\x00") {
        return Some(ArchiveFormat::Other("tar.xz"));
    }
    if bytes.starts_with(b"\x28\xb5\x2f\xfd") {
        return Some(ArchiveFormat::Other("tar.zst"));
    }
    if bytes.len() > 262 && &bytes[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    // ZIP with prepended data: bounded backward scan for the end-of-central-directory record.
    const EOCD_MIN: usize = 22;
    if bytes.len() >= EOCD_MIN {
        let start = bytes.len() - EOCD_MIN;
        let limit = start.saturating_sub(0xFFFF);
        for off in (limit..=start).rev() {
            if &bytes[off..off + 4] == b"PK\x05\x06" {
                return Some(ArchiveFormat::Zip);
            }
        }
    }
    None
}

/// `(path, is_dir, size)` of every member, paths normalized (no `./`, leading or trailing `/`).
fn archive_entries(
    bytes: &[u8],
    format: ArchiveFormat,
) -> Result<Vec<(String, bool, u64)>, String> {
    let norm = |p: &str| {
        let p = p.trim_start_matches("./").trim_start_matches('/');
        p.trim_end_matches('/').to_string()
    };
    let mut out = Vec::new();
    match format {
        ArchiveFormat::Zip => {
            let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            for i in 0..zip.len() {
                let f = zip.by_index_raw(i).map_err(|e| e.to_string())?;
                let name = f.name().map_err(|e| e.to_string())?.into_owned();
                out.push((norm(&name), f.is_dir(), f.size()));
            }
        }
        ArchiveFormat::Tar | ArchiveFormat::TarGz => {
            let reader: Box<dyn Read + '_> = if format == ArchiveFormat::TarGz {
                Box::new(flate2::read::GzDecoder::new(bytes))
            } else {
                Box::new(bytes)
            };
            let mut archive = tar::Archive::new(reader);
            for entry in archive.entries().map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry
                    .path()
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .into_owned();
                let is_dir = entry.header().entry_type().is_dir();
                out.push((norm(&path), is_dir, entry.header().size().unwrap_or(0)));
            }
        }
        ArchiveFormat::Other(name) => return Err(format!("Unsupported archive format: {name}")),
    }
    out.retain(|(p, _, _)| !p.is_empty());
    Ok(out)
}

/// One line per top-level entry: `dir/`, or `file (size)`; sorted case-insensitively.
pub fn list_archive_root(
    bytes: &[u8],
    format: ArchiveFormat,
    limit: usize,
) -> Result<String, String> {
    let entries = archive_entries(bytes, format)?;
    let explicit: HashMap<&str, (bool, u64)> = entries
        .iter()
        .map(|(p, d, s)| (p.as_str(), (*d, *s)))
        .collect();
    let mut children: Vec<(String, bool, u64)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (path, _, size) in &entries {
        let segment = path.split('/').next().unwrap_or("");
        if segment.is_empty() || !seen.insert(segment.to_string()) {
            continue;
        }
        let own = explicit.get(segment);
        let is_dir = own.is_some_and(|(d, _)| *d) || path.contains('/');
        let size = if is_dir {
            0
        } else {
            own.map_or(*size, |(_, s)| *s)
        };
        children.push((segment.to_string(), is_dir, size));
    }
    children.sort_by_key(|(n, _, _)| n.to_lowercase());
    let lines: Vec<String> = children
        .into_iter()
        .take(limit)
        .map(|(name, is_dir, size)| {
            if is_dir {
                format!("{name}/")
            } else if size > 0 {
                format!("{name} ({})", format_bytes(size as usize))
            } else {
                name
            }
        })
        .collect();
    if lines.is_empty() {
        return Ok("(empty archive directory)".into());
    }
    Ok(lines.join("\n"))
}

// =============================================================================
// Images
// =============================================================================

const IMAGE_MAX_DIMENSION: u32 = 1568;
const IMAGE_MIN_DIMENSION: u32 = 200;
const JPEG_QUALITY: u8 = 80;

pub struct ResizedImage {
    pub buffer: Vec<u8>,
    pub mime_type: String,
    pub original_width: u32,
    pub original_height: u32,
    pub width: u32,
    pub height: u32,
    pub was_resized: bool,
}

fn encode(img: &DynamicImage, jpeg_quality: Option<u8>) -> Option<(Vec<u8>, &'static str)> {
    let mut buf = Vec::new();
    match jpeg_quality {
        Some(q) => {
            let rgb = img.to_rgb8();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, q)
                .encode_image(&rgb)
                .ok()?;
            Some((buf, "image/jpeg"))
        }
        None => {
            img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
                .ok()?;
            Some((buf, "image/png"))
        }
    }
}

/// Decode `bytes` and fit it for inline display: at most 1568px per edge, at least 200px on the
/// short edge, within `max_bytes` (PNG or JPEG, whichever is smaller). `None` when undecodable.
pub fn resize_image(bytes: &[u8], max_bytes: usize) -> Option<ResizedImage> {
    let format = image::guess_format(bytes).ok()?;
    let img = image::load_from_memory_with_format(bytes, format).ok()?;
    let (ow, oh) = img.dimensions();
    if ow == 0 || oh == 0 {
        return None;
    }
    let source_mime = format.to_mime_type().to_string();
    if (IMAGE_MIN_DIMENSION..=IMAGE_MAX_DIMENSION).contains(&ow)
        && (IMAGE_MIN_DIMENSION..=IMAGE_MAX_DIMENSION).contains(&oh)
        && bytes.len() <= max_bytes / 4
    {
        return Some(ResizedImage {
            buffer: bytes.to_vec(),
            mime_type: source_mime,
            original_width: ow,
            original_height: oh,
            width: ow,
            height: oh,
            was_resized: false,
        });
    }
    let (mut w, mut h) = (ow as f64, oh as f64);
    let max = IMAGE_MAX_DIMENSION as f64;
    if w > max {
        h = (h * max / w).round();
        w = max;
    }
    if h > max {
        w = (w * max / h).round();
        h = max;
    }
    let min = IMAGE_MIN_DIMENSION as f64;
    if w < min || h < min {
        let up = (min / w.min(h)).min(max / w).min(max / h);
        if up > 1.0 {
            w = (w * up).round();
            h = (h * up).round();
        }
    }
    let opaque = !img.color().has_alpha() || img.to_rgba8().pixels().all(|p| p[3] == 255);
    let mut scale = 1.0f64;
    let mut best: Option<(Vec<u8>, &'static str, u32, u32)> = None;
    while best.is_none() || best.as_ref().is_some_and(|b| b.0.len() > max_bytes) {
        let tw = ((w * scale).round() as u32).max(1);
        let th = ((h * scale).round() as u32).max(1);
        let resized = if tw == ow && th == oh {
            img.clone()
        } else {
            img.resize_exact(tw, th, FilterType::Lanczos3)
        };
        let mut candidates: Vec<(Vec<u8>, &'static str)> = Vec::new();
        candidates.extend(encode(&resized, None));
        if opaque {
            for q in [JPEG_QUALITY, 60, 40] {
                if let Some(c) = encode(&resized, Some(q)) {
                    let fits = c.0.len() <= max_bytes;
                    candidates.push(c);
                    if fits {
                        break;
                    }
                }
            }
        }
        let smallest = candidates.into_iter().min_by_key(|c| c.0.len())?;
        best = Some((smallest.0, smallest.1, tw, th));
        if tw <= 64 || th <= 64 {
            break;
        }
        scale *= 0.75;
    }
    let (buffer, mime, width, height) = best?;
    Some(ResizedImage {
        buffer,
        mime_type: mime.to_string(),
        original_width: ow,
        original_height: oh,
        width,
        height,
        was_resized: true,
    })
}

/// `[Image: original WxH, displayed at wxh. …]` when the image was resized.
pub fn format_dimension_note(r: &ResizedImage) -> Option<String> {
    if !r.was_resized || (r.width == r.original_width && r.height == r.original_height) {
        return None;
    }
    let scale = r.original_width as f64 / r.width as f64;
    Some(format!(
        "[Image: original {}x{}, displayed at {}x{}. Multiply coordinates by {scale:.2} to map to original image.]",
        r.original_width, r.original_height, r.width, r.height
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_hints() {
        assert_eq!(
            get_extension_hint("https://a.com/x/report.PDF", None),
            ".pdf"
        );
        assert_eq!(
            get_extension_hint("https://a.com/x.tar.gz", None),
            ".tar.gz"
        );
        assert_eq!(
            get_extension_hint("https://a.com/dl", Some("attachment; filename=\"a.docx\"")),
            ".docx"
        );
        assert_eq!(get_extension_hint("https://a.com/", None), "");
    }

    #[test]
    fn notebook_cells() {
        let nb = r##"{"cells":[{"cell_type":"markdown","source":["# T\n","# %% [code]"]},{"cell_type":"code","source":"x = 1"}]}"##;
        assert_eq!(
            notebook_to_editable_text(nb, "n.ipynb").unwrap(),
            "# %% [markdown] cell:0\n# T\n# %%% [code]\n\n# %% [code] cell:1\nx = 1"
        );
    }

    #[test]
    fn zip_listing() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            w.start_file("b.txt", o).unwrap();
            std::io::Write::write_all(&mut w, b"hello").unwrap();
            w.start_file("dir/a.txt", o).unwrap();
            w.finish().unwrap();
        }
        let bytes = buf.into_inner();
        assert_eq!(sniff_archive_format(&bytes), Some(ArchiveFormat::Zip));
        assert_eq!(
            list_archive_root(&bytes, ArchiveFormat::Zip, 500).unwrap(),
            "b.txt (5B)\ndir/"
        );
    }

    #[test]
    fn image_resize_small_png_upscaled() {
        let img = DynamicImage::new_rgb8(10, 10);
        let (png, _) = encode(&img, None).unwrap();
        let r = resize_image(&png, MAX_INLINE_IMAGE_OUTPUT_BYTES).unwrap();
        assert_eq!((r.width, r.height), (200, 200));
        assert!(r.buffer.len() <= MAX_INLINE_IMAGE_OUTPUT_BYTES);
    }
}
