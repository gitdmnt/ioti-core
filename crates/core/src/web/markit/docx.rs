//! omp `markit/converters/docx.ts` over pi-utils `docx/converter.ts` (a mammoth-compatible
//! DOCX → HTML reader), then turndown. Images become `<!-- image: image_N -->` placeholders.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use roxmltree::Node;

use super::ConvertError;
use super::package::{ZipPackage, attr, child, parse_xml};
use super::turndown::{normalize_tables_html, turndown};

pub(super) fn convert(input: &[u8]) -> Result<String, ConvertError> {
    static DATA_IMAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"!\[([^\]]*)\]\(data:[^)]*\)").unwrap());

    let html = convert_to_html(input)?;
    let markdown = turndown(&normalize_tables_html(&html))?;
    let markdown = DATA_IMAGE.replace_all(&markdown, "<!-- image: $1 -->");
    Ok(markdown.trim().to_string())
}

#[derive(Clone, Copy, Default)]
struct Formatting {
    bold: Option<bool>,
    italic: Option<bool>,
    strike: Option<bool>,
    /// `Some(true)` superscript, `Some(false)` subscript.
    superscript: Option<bool>,
}

impl Formatting {
    fn merge(self, over: Formatting) -> Formatting {
        Formatting {
            bold: over.bold.or(self.bold),
            italic: over.italic.or(self.italic),
            strike: over.strike.or(self.strike),
            superscript: over.superscript.or(self.superscript),
        }
    }
}

#[derive(Clone)]
struct NumberingRef {
    id: String,
    level: i64,
}

struct Style {
    name: String,
    based_on: Option<String>,
    formatting: Formatting,
    numbering: Option<NumberingRef>,
}

struct Relationship {
    target: String,
    external: bool,
}

struct ListInfo {
    level: i64,
    ordered: bool,
}

enum Block {
    Paragraph {
        html: String,
        tag: String,
        list: Option<ListInfo>,
    },
    Html(String),
}

struct Context<'z, 'f> {
    zip: ZipPackage<'z>,
    relationships: HashMap<String, Relationship>,
    styles: HashMap<String, Style>,
    /// numId → level → ordered
    numbering: HashMap<String, HashMap<i64, bool>>,
    footnotes: HashMap<String, Node<'f, 'f>>,
    used_footnotes: Vec<String>,
    footnote_ordinals: HashMap<String, usize>,
    image_count: usize,
}

const IMAGE_CONTENT_TYPE_BY_EXTENSION: [(&str, &str); 9] = [
    ("bmp", "image/bmp"),
    ("gif", "image/gif"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("png", "image/png"),
    ("svg", "image/svg+xml"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("webp", "image/webp"),
];

fn convert_to_html(input: &[u8]) -> Result<String, ConvertError> {
    let mut zip = ZipPackage::open(input)?;
    let document_xml = zip
        .read_text("word/document.xml")?
        .ok_or("Invalid DOCX: missing word/document.xml")?;
    let rels_xml = zip.read_text("word/_rels/document.xml.rels")?;
    let styles_xml = zip.read_text("word/styles.xml")?;
    let numbering_xml = zip.read_text("word/numbering.xml")?;
    let footnotes_xml = zip.read_text("word/footnotes.xml")?;
    let footnotes_doc = footnotes_xml.as_deref().map(parse_xml).transpose()?;

    let mut context = Context {
        zip,
        relationships: parse_relationships(rels_xml.as_deref())?,
        styles: parse_styles(styles_xml.as_deref())?,
        numbering: parse_numbering(numbering_xml.as_deref())?,
        footnotes: footnotes_doc
            .as_ref()
            .map(|doc| {
                elements(doc.root_element())
                    .filter(|e| e.tag_name().name() == "footnote")
                    .filter_map(|e| {
                        let id = attr(Some(e), "id")?;
                        (!id.starts_with('-')).then(|| (id.to_string(), e))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        used_footnotes: Vec::new(),
        footnote_ordinals: HashMap::new(),
        image_count: 0,
    };
    let document = parse_xml(&document_xml)?;
    let body = child(Some(document.root_element()), "body")
        .ok_or("Invalid DOCX: missing document body")?;
    let blocks = parse_blocks(elements(body), &mut context)?;
    let mut html = render_blocks(&blocks);
    html.push_str(&render_footnotes(&mut context)?);
    Ok(html)
}

fn elements<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children().filter(Node::is_element)
}

fn local<'a>(node: Node<'a, '_>) -> &'a str {
    node.tag_name().name()
}

/// JS `Number.parseInt(value, 10)`: leading optional sign and digits, else `None`.
fn parse_int(value: &str) -> Option<i64> {
    let s = value.trim_start();
    let (sign, digits) = match s.as_bytes().first() {
        Some(b'-') => (-1, &s[1..]),
        Some(b'+') => (1, &s[1..]),
        _ => (1, s),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    digits[..end].parse::<i64>().ok().map(|n| sign * n)
}

fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attribute(value: &str) -> String {
    escape_text(value).replace('"', "&quot;")
}

/// A `w:b`-style toggle: present and not `0`/`false`/`off`/`none`.
fn enabled(property: Option<Node>) -> Option<bool> {
    let property = property?;
    let value = attr(Some(property), "val").map(str::to_lowercase);
    Some(!matches!(
        value.as_deref(),
        Some("0" | "false" | "off" | "none")
    ))
}

fn formatting_from_properties(properties: Option<Node>) -> Formatting {
    let Some(props) = properties else {
        return Formatting::default();
    };
    let superscript = match attr(child(Some(props), "vertAlign"), "val") {
        Some("superscript") => Some(true),
        Some("subscript") => Some(false),
        _ => None,
    };
    Formatting {
        bold: enabled(child(Some(props), "b")),
        italic: enabled(child(Some(props), "i")),
        strike: enabled(child(Some(props), "strike"))
            .or_else(|| enabled(child(Some(props), "dstrike"))),
        superscript,
    }
}

fn parse_numbering_reference(properties: Option<Node>) -> Option<NumberingRef> {
    let number_properties = child(properties, "numPr");
    let id = attr(child(number_properties, "numId"), "val")?;
    if id.is_empty() || id == "0" {
        return None;
    }
    let level = attr(child(number_properties, "ilvl"), "val")
        .and_then(parse_int)
        .unwrap_or(0);
    Some(NumberingRef {
        id: id.to_string(),
        level,
    })
}

fn parse_styles(xml: Option<&str>) -> Result<HashMap<String, Style>, ConvertError> {
    let mut styles = HashMap::new();
    let Some(xml) = xml else { return Ok(styles) };
    let doc = parse_xml(xml)?;
    for element in elements(doc.root_element()).filter(|e| local(*e) == "style") {
        let Some(id) = attr(Some(element), "styleId").filter(|id| !id.is_empty()) else {
            continue;
        };
        if !matches!(attr(Some(element), "type"), Some("paragraph" | "character")) {
            continue;
        }
        styles.insert(
            id.to_string(),
            Style {
                name: attr(child(Some(element), "name"), "val")
                    .unwrap_or(id)
                    .to_string(),
                based_on: attr(child(Some(element), "basedOn"), "val").map(str::to_string),
                formatting: formatting_from_properties(child(Some(element), "rPr")),
                numbering: parse_numbering_reference(child(Some(element), "pPr")),
            },
        );
    }
    Ok(styles)
}

fn resolve_style_formatting<'s>(
    style: Option<(&'s str, &'s Style)>,
    styles: &'s HashMap<String, Style>,
    visited: &mut HashSet<&'s str>,
) -> Formatting {
    let Some((id, style)) = style else {
        return Formatting::default();
    };
    if !visited.insert(id) {
        return Formatting::default();
    }
    let base = style
        .based_on
        .as_deref()
        .map(|b| {
            resolve_style_formatting(
                styles.get_key_value(b).map(|(k, v)| (k.as_str(), v)),
                styles,
                visited,
            )
        })
        .unwrap_or_default();
    base.merge(style.formatting)
}

fn resolve_style_numbering<'s>(
    style: Option<(&'s str, &'s Style)>,
    styles: &'s HashMap<String, Style>,
    visited: &mut HashSet<&'s str>,
) -> Option<NumberingRef> {
    let (id, style) = style?;
    if !visited.insert(id) {
        return None;
    }
    style.numbering.clone().or_else(|| {
        let base = styles.get_key_value(style.based_on.as_deref()?)?;
        resolve_style_numbering(Some((base.0.as_str(), base.1)), styles, visited)
    })
}

fn parse_relationships(xml: Option<&str>) -> Result<HashMap<String, Relationship>, ConvertError> {
    let mut relationships = HashMap::new();
    let Some(xml) = xml else {
        return Ok(relationships);
    };
    let doc = parse_xml(xml)?;
    for element in elements(doc.root_element()).filter(|e| local(*e) == "Relationship") {
        let (Some(id), Some(target)) = (attr(Some(element), "Id"), attr(Some(element), "Target"))
        else {
            continue;
        };
        if id.is_empty() || target.is_empty() {
            continue;
        }
        relationships.insert(
            id.to_string(),
            Relationship {
                target: target.to_string(),
                external: attr(Some(element), "TargetMode") == Some("External"),
            },
        );
    }
    Ok(relationships)
}

fn parse_numbering(xml: Option<&str>) -> Result<HashMap<String, HashMap<i64, bool>>, ConvertError> {
    let mut result = HashMap::new();
    let Some(xml) = xml else { return Ok(result) };
    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    let mut abstract_levels: HashMap<&str, HashMap<i64, bool>> = HashMap::new();
    for abstract_num in elements(root).filter(|e| local(*e) == "abstractNum") {
        let Some(id) = attr(Some(abstract_num), "abstractNumId").filter(|id| !id.is_empty()) else {
            continue;
        };
        let levels = elements(abstract_num)
            .filter(|e| local(*e) == "lvl")
            .map(|level| {
                let index = parse_int(attr(Some(level), "ilvl").unwrap_or("0")).unwrap_or(0);
                (
                    index,
                    attr(child(Some(level), "numFmt"), "val") != Some("bullet"),
                )
            })
            .collect();
        abstract_levels.insert(id, levels);
    }
    for number in elements(root).filter(|e| local(*e) == "num") {
        let id = attr(Some(number), "numId").filter(|id| !id.is_empty());
        let abstract_id =
            attr(child(Some(number), "abstractNumId"), "val").filter(|id| !id.is_empty());
        if let (Some(id), Some(abstract_id)) = (id, abstract_id) {
            result.insert(
                id.to_string(),
                abstract_levels
                    .get(abstract_id)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
    Ok(result)
}

/// `p` or `h1`–`h6` for a paragraph style (mammoth's default heading style map).
fn paragraph_tag(context: &Context, style_id: Option<&str>) -> String {
    static HEADING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:heading\s*|heading)([1-6])$").unwrap());
    let Some(style_id) = style_id else {
        return "p".into();
    };
    let name = context
        .styles
        .get(style_id)
        .map_or(style_id, |s| s.name.as_str());
    HEADING
        .captures(name)
        .map_or_else(|| "p".into(), |c| format!("h{}", &c[1]))
}

/// posix `normalize(join("word", target))`, or the target without its leading `/`.
fn relationship_path(target: &str) -> String {
    if let Some(abs) = target.strip_prefix('/') {
        return abs.to_string();
    }
    let joined = format!("word/{target}");
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            seg => parts.push(seg),
        }
    }
    parts.join("/")
}

fn render_formatting(value: String, formatting: Formatting) -> String {
    let mut html = value;
    if formatting.strike == Some(true) {
        html = format!("<s>{html}</s>");
    }
    match formatting.superscript {
        Some(false) => html = format!("<sub>{html}</sub>"),
        Some(true) => html = format!("<sup>{html}</sup>"),
        None => {}
    }
    if formatting.italic == Some(true) {
        html = format!("<em>{html}</em>");
    }
    if formatting.bold == Some(true) {
        html = format!("<strong>{html}</strong>");
    }
    html
}

/// omp's markit image converter without an image directory: an empty data URI the caller
/// replaces with a placeholder comment.
fn render_image(element: Node, context: &mut Context) -> String {
    let blip = element
        .descendants()
        .skip(1)
        .find(|n| n.is_element() && local(*n) == "blip");
    let Some(relationship) = attr(blip, "embed").and_then(|id| context.relationships.get(id))
    else {
        return String::new();
    };
    if relationship.external {
        return String::new();
    }
    let member_path = relationship_path(&relationship.target);
    if !context.zip.members().contains(&member_path) {
        return String::new();
    }
    let extension = member_path
        .rsplit_once('/')
        .map_or(member_path.as_str(), |(_, name)| name)
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_lowercase())
        .unwrap_or_default();
    let content_type = IMAGE_CONTENT_TYPE_BY_EXTENSION
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map_or("application/octet-stream", |(_, ct)| ct);
    context.image_count += 1;
    format!(
        "<img alt=\"{}\" src=\"{}\" />",
        escape_attribute(&format!("image_{}", context.image_count)),
        escape_attribute(&format!("data:{content_type};base64,"))
    )
}

fn render_footnote_reference(element: Node, context: &mut Context) -> String {
    let Some(id) = attr(Some(element), "id").filter(|id| context.footnotes.contains_key(*id))
    else {
        return String::new();
    };
    let ordinal = match context.footnote_ordinals.get(id) {
        Some(ordinal) => *ordinal,
        None => {
            let ordinal = context.used_footnotes.len() + 1;
            context.footnote_ordinals.insert(id.to_string(), ordinal);
            context.used_footnotes.push(id.to_string());
            ordinal
        }
    };
    let id = escape_attribute(id);
    format!("<sup><a href=\"#footnote-{id}\" id=\"footnote-ref-{id}\">[{ordinal}]</a></sup>")
}

fn render_inline_children(element: Node, context: &mut Context) -> String {
    let mut html = String::new();
    for child_node in elements(element) {
        match local(child_node) {
            "r" => html.push_str(&render_run(child_node, context)),
            "hyperlink" => {
                let contents = render_inline_children(child_node, context);
                let target = match attr(Some(child_node), "id") {
                    Some(rid) => context.relationships.get(rid).map(|r| r.target.clone()),
                    None => attr(Some(child_node), "anchor")
                        .filter(|a| !a.is_empty())
                        .map(|a| format!("#{a}")),
                };
                match target {
                    Some(target) => html.push_str(&format!(
                        "<a href=\"{}\">{contents}</a>",
                        escape_attribute(&target)
                    )),
                    None => html.push_str(&contents),
                }
            }
            "del" => {}
            _ => html.push_str(&render_inline_children(child_node, context)),
        }
    }
    html
}

fn render_run(run: Node, context: &mut Context) -> String {
    let properties = child(Some(run), "rPr");
    let style_id = attr(child(properties, "rStyle"), "val").filter(|id| !id.is_empty());
    let style = style_id
        .and_then(|id| context.styles.get_key_value(id))
        .map(|(k, v)| (k.as_str(), v));
    let mut formatting = resolve_style_formatting(style, &context.styles, &mut HashSet::new())
        .merge(formatting_from_properties(properties));
    if let Some(id) = style_id {
        let name = style.map_or(id, |(_, s)| s.name.as_str());
        if name.to_lowercase() == "strong" {
            formatting.bold = Some(true);
        }
    }
    let mut value = String::new();
    for child_node in elements(run) {
        match local(child_node) {
            "t" | "instrText" => {
                for text in child_node
                    .children()
                    .filter(Node::is_text)
                    .filter_map(|t| t.text())
                {
                    value.push_str(&escape_text(text));
                }
            }
            "tab" => value.push('\t'),
            "br" => {
                if attr(Some(child_node), "type") != Some("page") {
                    value.push_str("<br />");
                }
            }
            "noBreakHyphen" => value.push('\u{2011}'),
            "softHyphen" => value.push('\u{ad}'),
            "drawing" | "pict" => value.push_str(&render_image(child_node, context)),
            "footnoteReference" => value.push_str(&render_footnote_reference(child_node, context)),
            _ => {}
        }
    }
    render_formatting(value, formatting)
}

fn parse_paragraph(element: Node, context: &mut Context) -> Option<Block> {
    let properties = child(Some(element), "pPr");
    let style_id = attr(child(properties, "pStyle"), "val").filter(|id| !id.is_empty());
    let tag = paragraph_tag(context, style_id);
    let numbering_reference = parse_numbering_reference(properties).or_else(|| {
        let style = style_id
            .and_then(|id| context.styles.get_key_value(id))
            .map(|(k, v)| (k.as_str(), v));
        resolve_style_numbering(style, &context.styles, &mut HashSet::new())
    });
    let html = render_inline_children(element, context);
    if html.is_empty() && numbering_reference.is_none() {
        return None;
    }
    let list = numbering_reference.map(|r| ListInfo {
        level: r.level,
        ordered: context
            .numbering
            .get(&r.id)
            .and_then(|levels| levels.get(&r.level))
            .copied()
            .unwrap_or(true),
    });
    Some(Block::Paragraph { html, tag, list })
}

type ListItem<'b> = (&'b str, &'b ListInfo);

fn render_list(items: &[ListItem], start: usize, level: i64) -> (String, usize) {
    let ordered = items[start].1.ordered;
    let tag = if ordered { "ol" } else { "ul" };
    let mut html = format!("<{tag}>");
    let mut index = start;
    while index < items.len() {
        let (item_html, list) = items[index];
        if list.level < level
            || (list.level == level && list.ordered != ordered)
            || list.level > level
        {
            break;
        }
        html.push_str("<li>");
        html.push_str(item_html);
        index += 1;
        while index < items.len() && items[index].1.level > level {
            let (nested, next) = render_list(items, index, items[index].1.level);
            html.push_str(&nested);
            index = next;
        }
        html.push_str("</li>");
    }
    html.push_str(&format!("</{tag}>"));
    (html, index)
}

fn render_blocks(blocks: &[Block]) -> String {
    let mut html = String::new();
    let mut index = 0;
    while index < blocks.len() {
        match &blocks[index] {
            Block::Html(block) => {
                html.push_str(block);
                index += 1;
            }
            Block::Paragraph {
                html: inner,
                tag,
                list: None,
            } => {
                html.push_str(&format!("<{tag}>{inner}</{tag}>"));
                index += 1;
            }
            Block::Paragraph { list: Some(_), .. } => {
                let mut items: Vec<ListItem> = Vec::new();
                while let Some(Block::Paragraph {
                    html: inner,
                    list: Some(list),
                    ..
                }) = blocks.get(index)
                {
                    items.push((inner.as_str(), list));
                    index += 1;
                }
                let mut item_index = 0;
                while item_index < items.len() {
                    let (rendered, next) =
                        render_list(&items, item_index, items[item_index].1.level);
                    html.push_str(&rendered);
                    item_index = next;
                }
            }
        }
    }
    html
}

struct TableCell {
    html: String,
    column_span: i64,
    row_span: i64,
}

fn render_table(element: Node, context: &mut Context) -> Result<String, ConvertError> {
    let mut cells: Vec<TableCell> = Vec::new();
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut active: HashMap<i64, usize> = HashMap::new();
    for row_element in elements(element).filter(|e| local(*e) == "tr") {
        let mut row = Vec::new();
        let mut next_active = HashMap::new();
        let mut column = 0;
        let mut extended = HashSet::new();
        for cell_element in elements(row_element).filter(|e| local(*e) == "tc") {
            let properties = child(Some(cell_element), "tcPr");
            let span = attr(child(properties, "gridSpan"), "val")
                .and_then(parse_int)
                .filter(|n| *n != 0)
                .unwrap_or(1);
            let vertical_merge = child(properties, "vMerge");
            let restart = attr(vertical_merge, "val") == Some("restart");
            let html = render_blocks(&parse_blocks(elements(cell_element), context)?);
            if vertical_merge.is_some()
                && !restart
                && let Some(&origin) = active.get(&column)
            {
                if extended.insert(origin) {
                    cells[origin].row_span += 1;
                }
                for offset in 0..span {
                    next_active.insert(column + offset, origin);
                }
                column += span;
                continue;
            }
            cells.push(TableCell {
                html,
                column_span: span,
                row_span: 1,
            });
            let cell = cells.len() - 1;
            row.push(cell);
            if restart {
                for offset in 0..span {
                    next_active.insert(column + offset, cell);
                }
            }
            column += span;
        }
        rows.push(row);
        active = next_active;
    }
    let mut html = String::from("<table>");
    for row in rows {
        html.push_str("<tr>");
        for cell in row.into_iter().map(|i| &cells[i]) {
            let column_span = if cell.column_span > 1 {
                format!(" colspan=\"{}\"", cell.column_span)
            } else {
                String::new()
            };
            let row_span = if cell.row_span > 1 {
                format!(" rowspan=\"{}\"", cell.row_span)
            } else {
                String::new()
            };
            html.push_str(&format!("<td{column_span}{row_span}>{}</td>", cell.html));
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");
    Ok(html)
}

fn parse_blocks<'a, 'i: 'a>(
    nodes: impl Iterator<Item = Node<'a, 'i>>,
    context: &mut Context,
) -> Result<Vec<Block>, ConvertError> {
    let mut blocks = Vec::new();
    for element in nodes {
        match local(element) {
            "p" => blocks.extend(parse_paragraph(element, context)),
            "tbl" => blocks.push(Block::Html(render_table(element, context)?)),
            "sdt" | "customXml" => blocks.extend(parse_blocks(elements(element), context)?),
            _ => {}
        }
    }
    Ok(blocks)
}

fn render_footnotes(context: &mut Context) -> Result<String, ConvertError> {
    if context.used_footnotes.is_empty() {
        return Ok(String::new());
    }
    let mut html = String::from("<ol>");
    // Rendering a note can reference further notes; those render too.
    let mut index = 0;
    while index < context.used_footnotes.len() {
        let id = context.used_footnotes[index].clone();
        index += 1;
        let Some(&element) = context.footnotes.get(&id) else {
            continue;
        };
        let mut contents = render_blocks(&parse_blocks(elements(element), context)?);
        let id = escape_attribute(&id);
        let backlink = format!("<a href=\"#footnote-ref-{id}\">↑</a>");
        match contents.rfind("</p>") {
            Some(last) => contents.insert_str(last, &format!(" {backlink}")),
            None => contents.push_str(&backlink),
        }
        html.push_str(&format!("<li id=\"footnote-{id}\">{contents}</li>"));
    }
    html.push_str("</ol>");
    Ok(html)
}
