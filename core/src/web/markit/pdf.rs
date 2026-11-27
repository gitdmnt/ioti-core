//! omp `markit/converters/pdf`: page text via `pdf-extract` (omp uses pi-natives `pdfToMarkdown`),
//! plus omp's notice listing pages that yielded no text and need OCR.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::{ConvertError, panic_message};

pub(super) fn convert(input: &[u8]) -> Result<String, ConvertError> {
    // pdf-extract panics on some malformed documents; surface that as a conversion error.
    let pages = catch_unwind(AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem_by_pages(input)
    }))
    .map_err(panic_message)
    .and_then(|r| r.map_err(|e| e.to_string()))
    .map_err(|e| format!("PDF conversion failed: {e}"))?;

    let mut texts = Vec::new();
    let mut pages_needing_ocr = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let text = page.trim();
        if text.is_empty() {
            pages_needing_ocr.push(i + 1);
        } else {
            texts.push(text);
        }
    }
    let markdown = texts.join("\n\n");
    if pages_needing_ocr.is_empty() {
        return Ok(markdown);
    }
    let pages = pages_needing_ocr
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    // omp also suggests reading `doc.pdf:page<N>.png`; the harness `read` tool cannot render pages.
    let notice = format!("Text extraction is incomplete for PDF pages {pages}.");
    Ok([markdown, notice]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}
