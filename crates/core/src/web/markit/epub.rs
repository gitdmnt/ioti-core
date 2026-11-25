//! omp `markit/converters/epub.ts`: a metadata header, then each spine document as markdown.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use roxmltree::Node;

use super::ConvertError;
use super::package::{ZipPackage, attr, children, parse_xml, path, text_value};
use super::turndown::{normalize_tables_html, turndown};

pub(super) fn convert(input: &[u8]) -> Result<String, ConvertError> {
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<script[\s\S]*?</script>").unwrap());
    static STYLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<style[\s\S]*?</style>").unwrap());

    let mut zip = ZipPackage::open(input)?;
    // content.opf path from container.xml
    let container_xml = zip
        .read_text("META-INF/container.xml")?
        .ok_or("Invalid EPUB: missing container.xml")?;
    let container = parse_xml(&container_xml)?;
    let opf_path = path(container.root_element(), &["rootfiles", "rootfile"])
        .and_then(|rootfile| attr(Some(rootfile), "full-path"))
        .filter(|p| !p.is_empty())
        .ok_or("Invalid EPUB: missing rootfile path")?
        .to_string();
    let opf_xml = zip
        .read_text(&opf_path)?
        .ok_or("Invalid EPUB: missing content.opf")?;
    let opf = parse_xml(&opf_xml)?;
    let package = opf.root_element();

    let metadata = path(package, &["metadata"]);
    let meta_text = |name: &'static str| -> Vec<String> {
        metadata
            .into_iter()
            .flat_map(|m| children(m, name))
            .map(text_value)
            .filter(|t| !t.is_empty())
            .collect()
    };
    // Only the first element counts for single-valued fields.
    let first = |name: &'static str| {
        metadata
            .and_then(|m| children(m, name).next())
            .map(text_value)
            .filter(|t| !t.is_empty())
    };
    let authors = meta_text("creator").join(", ");
    let fields = [
        ("Title", first("title")),
        ("Authors", (!authors.is_empty()).then_some(authors)),
        ("Language", first("language")),
        ("Publisher", first("publisher")),
        ("Date", first("date")),
        ("Description", first("description")),
    ];

    // Manifest id → href, spine order.
    let manifest: HashMap<&str, &str> = path(package, &["manifest"])
        .into_iter()
        .flat_map(|m| children(m, "item"))
        .filter_map(|item| Some((attr(Some(item), "id")?, attr(Some(item), "href")?)))
        .collect();
    let spine: Vec<&str> = path(package, &["spine"])
        .into_iter()
        .flat_map(|s| children(s, "itemref"))
        .filter_map(|item: Node| attr(Some(item), "idref"))
        .collect();
    let base_path = opf_path.rfind('/').map_or("", |i| &opf_path[..i]);

    let mut sections = Vec::new();
    let meta_lines: Vec<String> = fields
        .iter()
        .filter_map(|(key, value)| Some(format!("**{key}:** {}", value.as_ref()?)))
        .collect();
    if !meta_lines.is_empty() {
        sections.push(meta_lines.join("\n"));
    }
    for idref in spine {
        let Some(href) = manifest.get(idref) else {
            continue;
        };
        let file_path = if base_path.is_empty() {
            href.to_string()
        } else {
            format!("{base_path}/{href}")
        };
        let Some(html) = zip.read_text(&file_path)? else {
            continue;
        };
        let cleaned = SCRIPT.replace_all(&html, "");
        let cleaned = STYLE.replace_all(&cleaned, "");
        let md = turndown(&normalize_tables_html(&cleaned))?;
        let md = md.trim();
        if !md.is_empty() {
            sections.push(md.to_string());
        }
    }
    Ok(sections.join("\n\n").trim().to_string())
}
