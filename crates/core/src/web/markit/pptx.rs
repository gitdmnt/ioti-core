//! omp `markit/converters/pptx.ts`: slides in presentation order, first text shape as `#` title,
//! image placeholders, tables, and speaker notes.

use std::sync::LazyLock;

use regex::Regex;
use roxmltree::Node;

use super::ConvertError;
use super::package::{
    ZipPackage, attr, child, children, parse_xml, path, relationship_targets, text_value,
};

pub(super) fn convert(input: &[u8]) -> Result<String, ConvertError> {
    static SLIDE_FILE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^ppt/slides/slide(\d+)\.xml$").unwrap());

    let mut zip = ZipPackage::open(input)?;
    let pres_xml = zip
        .read_text("ppt/presentation.xml")?
        .ok_or("Invalid PPTX: missing presentation.xml")?;
    let pres = parse_xml(&pres_xml)?;
    let rels = relationship_targets(zip.read_text("ppt/_rels/presentation.xml.rels")?.as_deref())?;

    // Slide files in presentation order.
    let mut slide_paths: Vec<String> = path(pres.root_element(), &["sldIdLst"])
        .into_iter()
        .flat_map(|list| children(list, "sldId"))
        .filter_map(|sld| attr(Some(sld), "id").and_then(|id| rels.get(id)))
        .map(|target| format!("ppt/{target}"))
        .collect();
    // Unresolvable from rels: fall back to the slide files sorted by number.
    if slide_paths.is_empty() {
        let mut files: Vec<(u64, String)> = zip
            .members()
            .iter()
            .filter_map(|m| Some((SLIDE_FILE.captures(m)?[1].parse().unwrap_or(0), m.clone())))
            .collect();
        files.sort();
        slide_paths = files.into_iter().map(|(_, m)| m).collect();
    }

    let mut sections = Vec::new();
    let mut image_count = 0;
    for (i, slide_path) in slide_paths.iter().enumerate() {
        let slide_no = i + 1;
        let Some(slide_xml) = zip.read_text(slide_path)? else {
            continue;
        };
        let slide = parse_xml(&slide_xml)?;
        let Some(sp_tree) = path(slide.root_element(), &["cSld", "spTree"]) else {
            continue;
        };
        // Slide-level rels resolve image references.
        let slide_rels_path = format!(
            "{}.rels",
            slide_path.replacen("slides/slide", "slides/_rels/slide", 1)
        );
        let slide_rels = relationship_targets(zip.read_text(&slide_rels_path)?.as_deref())?;

        let mut lines = vec![format!("<!-- Slide {slide_no} -->")];
        let mut is_title = true;
        for shape in children(sp_tree, "sp") {
            let text = extract_text(shape);
            if text.is_empty() {
                continue;
            }
            if is_title {
                lines.push(format!("# {text}"));
                is_title = false;
            } else {
                lines.push(text);
            }
        }

        // Embedded images (no image directory: always a placeholder comment).
        for pic in children(sp_tree, "pic") {
            let Some(r_embed) = attr(path(pic, &["blipFill", "blip"]), "embed") else {
                continue;
            };
            let Some(target) = slide_rels.get(r_embed) else {
                continue;
            };
            let image_path = match target.strip_prefix('/') {
                Some(abs) => abs.to_string(),
                None => format!("ppt/slides/{target}"),
            };
            // ppt/slides/../media/image1.png → ppt/media/image1.png
            let mut parts: Vec<&str> = Vec::new();
            for seg in image_path.split('/') {
                if seg == ".." {
                    parts.pop();
                } else {
                    parts.push(seg);
                }
            }
            if !zip.members().contains(&parts.join("/")) {
                continue;
            }
            image_count += 1;
            let name = [&["nvSpPr", "cNvPr"][..], &["nvPicPr", "cNvPr"][..]]
                .iter()
                .find_map(|p| attr(path(pic, p), "name").filter(|n| !n.is_empty()))
                .map_or_else(|| format!("image_{image_count}"), str::to_string);
            lines.push(format!("<!-- image: {name} (slide {slide_no}) -->"));
        }

        for frame in children(sp_tree, "graphicFrame") {
            if let Some(table) = extract_table(frame) {
                lines.push(table);
            }
        }

        // Speaker notes.
        let note_file = slide_path.replacen("slides/slide", "notesSlides/notesSlide", 1);
        if let Some(note_xml) = zip.read_text(&note_file)? {
            let note = parse_xml(&note_xml)?;
            if let Some(note_tree) = path(note.root_element(), &["cSld", "spTree"]) {
                let note_texts: Vec<String> = children(note_tree, "sp")
                    // Skip the slide image placeholder.
                    .filter(|ns| {
                        attr(path(*ns, &["nvSpPr", "nvPr", "ph"]), "type") != Some("sldImg")
                    })
                    .map(extract_text)
                    .filter(|t| !t.is_empty())
                    .collect();
                if !note_texts.is_empty() {
                    lines.push("\n### Notes:".into());
                    lines.push(note_texts.join("\n"));
                }
            }
        }
        sections.push(lines.join("\n"));
    }
    Ok(sections.join("\n\n").trim().to_string())
}

/// `<a:t>` texts of a paragraph's `<a:r>` runs.
fn run_texts<'a, 'i: 'a>(paragraph: Node<'a, 'i>) -> impl Iterator<Item = String> + 'a {
    children(paragraph, "r")
        .filter_map(|r| child(Some(r), "t"))
        .map(text_value)
}

/// Text of a shape: one line per paragraph that has runs.
fn extract_text(shape: Node) -> String {
    let Some(tx_body) = child(Some(shape), "txBody") else {
        return String::new();
    };
    let lines: Vec<String> = children(tx_body, "p")
        .filter(|p| run_texts(*p).next().is_some())
        .map(|p| run_texts(p).collect::<String>())
        .collect();
    lines.join("\n").trim().to_string()
}

fn extract_table(frame: Node) -> Option<String> {
    let tbl = path(frame, &["graphic", "graphicData", "tbl"])?;
    let mut rows: Vec<Vec<String>> = children(tbl, "tr")
        .map(|row| {
            children(row, "tc")
                .map(|cell| {
                    let Some(tx_body) = child(Some(cell), "txBody") else {
                        return String::new();
                    };
                    children(tx_body, "p")
                        .flat_map(run_texts)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect()
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    let header = rows.remove(0);
    let mut lines = vec![
        format!("| {} |", header.join(" | ")),
        format!("| {} |", vec!["---"; header.len()].join(" | ")),
    ];
    for mut row in rows {
        if row.len() < header.len() {
            row.resize(header.len(), String::new());
        }
        lines.push(format!("| {} |", row.join(" | ")));
    }
    Some(lines.join("\n"))
}
