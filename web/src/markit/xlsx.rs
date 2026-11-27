//! omp `markit/converters/xlsx.ts`: one `## <sheet>` markdown table per worksheet.

use roxmltree::Node;

use super::ConvertError;
use super::package::{
    ZipPackage, attr, child, children, parse_xml, path, relationship_targets, text_value,
};

pub(super) fn convert(input: &[u8]) -> Result<String, ConvertError> {
    let mut zip = ZipPackage::open(input)?;
    // Cell text stays verbatim: no numeric coercion, so long digit strings and leading zeros survive.
    let ss_xml = zip.read_text("xl/sharedStrings.xml")?;
    let ss_doc = ss_xml.as_deref().map(parse_xml).transpose()?;
    let shared: Vec<Node> = ss_doc
        .as_ref()
        .map(|d| children(d.root_element(), "si").collect())
        .unwrap_or_default();

    let wb_xml = zip
        .read_text("xl/workbook.xml")?
        .ok_or("Invalid XLSX: missing workbook.xml")?;
    let wb = parse_xml(&wb_xml)?;
    let rels = relationship_targets(zip.read_text("xl/_rels/workbook.xml.rels")?.as_deref())?;

    let mut sections = Vec::new();
    let sheets = path(wb.root_element(), &["sheets"])
        .into_iter()
        .flat_map(|s| children(s, "sheet"));
    for sheet in sheets {
        let sheet_name = attr(Some(sheet), "name").unwrap_or_default();
        let Some(target) = attr(Some(sheet), "id").and_then(|id| rels.get(id)) else {
            continue;
        };
        let sheet_path = match target.strip_prefix('/') {
            Some(abs) => abs.to_string(),
            None => format!("xl/{target}"),
        };
        let Some(sheet_xml) = zip.read_text(&sheet_path)? else {
            continue;
        };
        let parsed = parse_xml(&sheet_xml)?;
        let Some(sheet_data) = path(parsed.root_element(), &["sheetData"]) else {
            continue;
        };
        let mut table_rows: Vec<Vec<String>> = children(sheet_data, "row")
            .map(|row| {
                children(row, "c")
                    .map(|cell| cell_value(cell, &shared))
                    .collect()
            })
            .collect();
        if table_rows.is_empty() {
            continue;
        }
        let max_cols = table_rows.iter().map(Vec::len).max().unwrap_or(0);
        for row in &mut table_rows {
            row.resize(max_cols, String::new());
        }
        sections.push(format!("## {sheet_name}"));
        let (header, body) = table_rows.split_first().expect("non-empty rows");
        let mut lines = vec![
            format!("| {} |", header.join(" | ")),
            format!("| {} |", vec!["---"; header.len()].join(" | ")),
        ];
        lines.extend(body.iter().map(|row| format!("| {} |", row.join(" | "))));
        sections.push(lines.join("\n"));
    }
    Ok(sections.join("\n\n"))
}

fn cell_value(cell: Node, shared: &[Node]) -> String {
    let value = child(Some(cell), "v").map(text_value);
    match attr(Some(cell), "t") {
        // Shared string; a non-numeric index reads as missing like JS `Number(v)` → NaN.
        Some("s") => value
            .and_then(|v| v.parse::<usize>().ok())
            .and_then(|i| shared.get(i))
            .map(|si| string_item(*si))
            .unwrap_or_default(),
        Some("inlineStr") => child(Some(cell), "is").map(string_item).unwrap_or_default(),
        Some("b") => if value.as_deref() == Some("1") {
            "TRUE"
        } else {
            "FALSE"
        }
        .into(),
        // Number or formula result.
        _ => value.unwrap_or_default(),
    }
}

/// Text of a `<si>`/`<is>` item: its `<t>`, else its rich-text runs joined.
fn string_item(item: Node) -> String {
    if let Some(t) = child(Some(item), "t") {
        return text_value(t);
    }
    children(item, "r")
        .map(|r| child(Some(r), "t").map(text_value).unwrap_or_default())
        .collect()
}
