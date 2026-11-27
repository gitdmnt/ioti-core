use std::io::{Cursor, Write};

use tokio_util::sync::CancellationToken;
use zip::write::{SimpleFileOptions, ZipWriter};

use super::{MarkitResult, convert_bytes};
use crate::web::http::Aborted;

fn zip(members: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in members {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

async fn convert(bytes: &[u8], ext: &str) -> MarkitResult {
    convert_bytes(bytes, ext, &CancellationToken::new())
        .await
        .unwrap()
}

const W: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing""#;
const RELS: &str = r#"xmlns="http://schemas.openxmlformats.org/package/2006/relationships""#;
const P: &str = r#"xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;
const S: &str = r#"xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

#[tokio::test]
async fn docx_headings_formatting_lists_tables_links_images() {
    let document = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document {W}><w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Report 1.0</w:t></w:r></w:p>
<w:p><w:r><w:t xml:space="preserve">Plain </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>bold</w:t></w:r><w:r><w:t xml:space="preserve"> and </w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>italic</w:t></w:r><w:r><w:t xml:space="preserve"> DOCX_NEEDLE_1 </w:t></w:r><w:r><w:rPr><w:strike/></w:rPr><w:t>gone</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>first bullet</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>second bullet</w:t></w:r></w:p>
<w:p><w:hyperlink r:id="rId2"><w:r><w:t>Example</w:t></w:r></w:hyperlink></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:p><w:r><w:t>alpha</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>42</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Pic" descr="chart"/><a:graphic><a:graphicData><a:blip r:embed="rId3"/></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>
</w:body></w:document>"#
    );
    let numbering = format!(
        r#"<w:numbering {W}><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#
    );
    let styles = format!(
        r#"<w:styles {W}><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/></w:style></w:styles>"#
    );
    let rels = format!(
        r#"<Relationships {RELS}><Relationship Id="rId2" Type="hyperlink" Target="https://example.com/" TargetMode="External"/><Relationship Id="rId3" Type="image" Target="media/image1.png"/></Relationships>"#
    );
    let bytes = zip(&[
        ("word/document.xml", &document),
        ("word/numbering.xml", &numbering),
        ("word/styles.xml", &styles),
        ("word/_rels/document.xml.rels", &rels),
        ("word/media/image1.png", "png"),
    ]);
    let result = convert(&bytes, "DOCX").await;
    assert!(result.ok, "{result:?}");
    let md = result.content;
    assert!(md.starts_with("# Report 1.0"), "{md}");
    assert!(
        md.contains("Plain **bold** and *italic* DOCX_NEEDLE_1 ~~gone~~"),
        "{md}"
    );
    assert!(md.contains("- first bullet\n- second bullet"), "{md}");
    assert!(md.contains("[Example](https://example.com/)"), "{md}");
    assert!(md.contains("| Name | Value |"), "{md}");
    assert!(md.contains("| alpha | 42 |"), "{md}");
    assert!(md.contains("<!-- image: image_1 -->"), "{md}");
}

#[tokio::test]
async fn xlsx_sheets_render_as_tables() {
    let workbook = format!(
        r#"<workbook {S}><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#
    );
    let rels = format!(
        r#"<Relationships {RELS}><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#
    );
    let shared = format!(
        r#"<sst {S}><si><t>Name</t></si><si><r><t>Qty</t></r><r><t>!</t></r></si><si><t>007</t></si></sst>"#
    );
    let sheet = format!(
        r#"<worksheet {S}><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="inlineStr"><is><t>Ok</t></is></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>12345678901234567890</v></c><c r="C2" t="b"><v>1</v></c></row>
<row r="3"><c r="A3" t="inlineStr"><is><t>short</t></is></c></row>
</sheetData></worksheet>"#
    );
    let bytes = zip(&[
        ("xl/workbook.xml", &workbook),
        ("xl/_rels/workbook.xml.rels", &rels),
        ("xl/sharedStrings.xml", &shared),
        ("xl/worksheets/sheet1.xml", &sheet),
    ]);
    let result = convert(&bytes, "xlsx").await;
    assert!(result.ok, "{result:?}");
    assert_eq!(
        result.content,
        "## Data\n\n| Name | Qty! | Ok |\n| --- | --- | --- |\n| 007 | 12345678901234567890 | TRUE |\n| short |  |  |"
    );
}

#[tokio::test]
async fn pptx_slides_titles_tables_notes() {
    let presentation = format!(
        r#"<p:presentation {P}><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst></p:presentation>"#
    );
    let rels = format!(
        r#"<Relationships {RELS}><Relationship Id="rId2" Target="slides/slide1.xml"/></Relationships>"#
    );
    let slide = format!(
        r#"<p:sld {P}><p:cSld><p:spTree>
<p:sp><p:txBody><a:p><a:r><a:t>Quarterly</a:t></a:r><a:r><a:t>Review</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:txBody><a:p><a:r><a:t>Line one</a:t></a:r></a:p><a:p/><a:p><a:r><a:t>Line two</a:t></a:r></a:p></p:txBody></p:sp>
<p:pic><p:nvPicPr><p:cNvPr id="4" name="Logo"/></p:nvPicPr><p:blipFill><a:blip r:embed="rId5"/></p:blipFill></p:pic>
<p:graphicFrame><a:graphic><a:graphicData><a:tbl>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>K</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>V</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>a</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
</a:tbl></a:graphicData></a:graphic></p:graphicFrame>
</p:spTree></p:cSld></p:sld>"#
    );
    let slide_rels = format!(
        r#"<Relationships {RELS}><Relationship Id="rId5" Target="../media/image1.png"/></Relationships>"#
    );
    let notes = format!(
        r#"<p:notes {P}><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="1" name="img"/><p:cNvSpPr/><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>skip</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:txBody><a:p><a:r><a:t>Speaker note</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:notes>"#
    );
    let bytes = zip(&[
        ("ppt/presentation.xml", &presentation),
        ("ppt/_rels/presentation.xml.rels", &rels),
        ("ppt/slides/slide1.xml", &slide),
        ("ppt/slides/_rels/slide1.xml.rels", &slide_rels),
        ("ppt/notesSlides/notesSlide1.xml", &notes),
        ("ppt/media/image1.png", "png"),
    ]);
    let result = convert(&bytes, ".pptx").await;
    assert!(result.ok, "{result:?}");
    assert_eq!(
        result.content,
        "<!-- Slide 1 -->\n# QuarterlyReview\nLine one\nLine two\n<!-- image: Logo (slide 1) -->\n| K | V |\n| --- | --- |\n| a |  |\n\n### Notes:\nSpeaker note"
    );
}

#[tokio::test]
async fn epub_metadata_and_spine() {
    let container = r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    let opf = r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title id="t">My Book</dc:title><dc:creator>Ann</dc:creator><dc:creator>Bob</dc:creator><dc:language>en</dc:language></metadata>
<manifest><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="ch2.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="c2"/><itemref idref="c1"/></spine></package>"#;
    let ch1 = r#"<?xml version="1.0" encoding="utf-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>c1</title><style>p{color:red}</style></head><body><h1>Chapter One</h1><p>Hello <em>world</em> snake_case.</p><script>alert(1)</script></body></html>"#;
    let ch2 = r#"<html><body><h2>Preface</h2><table><tr><td><p>A</p></td><td>B</td></tr><tr><td>1</td><td>2</td></tr></table></body></html>"#;
    let bytes = zip(&[
        ("mimetype", "application/epub+zip"),
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", opf),
        ("OEBPS/ch1.xhtml", ch1),
        ("OEBPS/ch2.xhtml", ch2),
    ]);
    let result = convert(&bytes, "epub").await;
    assert!(result.ok, "{result:?}");
    let md = result.content;
    assert!(
        md.starts_with("**Title:** My Book\n**Authors:** Ann, Bob\n**Language:** en\n\n## Preface"),
        "{md}"
    );
    assert!(md.contains("| A | B |"), "{md}");
    assert!(
        md.contains("# Chapter One\n\nHello *world* snake_case."),
        "{md}"
    );
    assert!(md.find("Preface") < md.find("Chapter One"), "{md}");
    assert!(!md.contains("alert") && !md.contains("color"), "{md}");
}

#[tokio::test]
async fn errors_are_normalized() {
    let unsupported = convert(b"x", "txt").await;
    assert_eq!(
        unsupported.error.as_deref(),
        Some("Unsupported format: .txt")
    );
    assert!(!unsupported.ok);

    let missing = convert(&zip(&[("a.txt", "a")]), ".xlsx").await;
    assert_eq!(
        missing.error.as_deref(),
        Some("Conversion failed:\n  xlsx: Invalid XLSX: missing workbook.xml")
    );

    let pdf = convert(b"not a pdf", ".pdf").await;
    assert!(
        pdf.error
            .as_deref()
            .is_some_and(|e| e.starts_with("Conversion failed:\n  pdf: PDF conversion failed:")),
        "{pdf:?}"
    );

    let empty_sheet = format!(r#"<workbook {S}><sheets/></workbook>"#);
    let empty = convert(&zip(&[("xl/workbook.xml", &empty_sheet)]), "xlsx").await;
    assert_eq!(
        empty.error.as_deref(),
        Some("Conversion produced no output")
    );
}

#[tokio::test]
async fn cancelled_before_start() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        convert_bytes(b"x", ".pdf", &cancel).await.unwrap_err(),
        Aborted
    );
}
