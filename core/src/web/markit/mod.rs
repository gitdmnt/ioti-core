//! Document → markdown conversion (omp `src/markit`, `utils/markit.ts`): pdf, docx, pptx, xlsx, epub.
//!
//! omp's on-disk conversion cache is not ported; every call converts.

mod docx;
mod epub;
mod package;
mod pdf;
mod pptx;
mod turndown;
mod xlsx;

#[cfg(test)]
mod tests;

use tokio_util::sync::CancellationToken;

use crate::web::http::Aborted;

/// Extensions `convert_bytes` handles: one per registered converter. Legacy binary formats
/// (`.doc`, `.ppt`, `.xls`, `.rtf`) are absent on purpose so they fall through to binary handling.
pub const CONVERTIBLE_EXTENSIONS: [&str; 5] = [".pdf", ".docx", ".pptx", ".xlsx", ".epub"];

#[derive(Clone, Debug, Default)]
pub struct MarkitResult {
    pub content: String,
    pub ok: bool,
    pub error: Option<String>,
}

/// A converter's failure message (omp throws `Error`s; only the message survives).
type ConvertError = String;

/// Bytes → markdown.
type Converter = fn(&[u8]) -> Result<String, ConvertError>;

/// Registered converters in omp order; the first that accepts the extension and succeeds wins.
const CONVERTERS: [(&str, &str, Converter); 5] = [
    ("pdf", ".pdf", pdf::convert),
    ("docx", ".docx", docx::convert),
    ("pptx", ".pptx", pptx::convert),
    ("xlsx", ".xlsx", xlsx::convert),
    ("epub", ".epub", epub::convert),
];

/// Convert `bytes` of a document with `extension` (with or without the dot) to markdown.
pub async fn convert_bytes(
    bytes: &[u8],
    extension: &str,
    cancel: &CancellationToken,
) -> Result<MarkitResult, Aborted> {
    if cancel.is_cancelled() {
        return Err(Aborted);
    }
    let extension = normalize_extension(extension);
    let input = bytes.to_vec();
    let task = tokio::task::spawn_blocking(move || convert(&input, &extension));
    let joined = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Aborted),
        joined = task => joined,
    };
    let outcome = joined.unwrap_or_else(|err| {
        Err(if err.is_panic() {
            panic_message(err.into_panic())
        } else {
            String::new()
        })
    });
    Ok(match outcome {
        Ok(markdown) => finalize_conversion(markdown),
        Err(error) => MarkitResult {
            content: String::new(),
            ok: false,
            error: Some(normalize_error(&error)),
        },
    })
}

/// omp `Markit.convert`: try each accepting converter, collecting failures.
fn convert(input: &[u8], extension: &str) -> Result<String, ConvertError> {
    let mut errors = Vec::new();
    for (name, accepted, run) in CONVERTERS {
        if accepted != extension {
            continue;
        }
        match run(input) {
            Ok(markdown) => return Ok(markdown),
            Err(error) => errors.push(format!("  {name}: {error}")),
        }
    }
    if !errors.is_empty() {
        return Err(format!("Conversion failed:\n{}", errors.join("\n")));
    }
    Err(format!("Unsupported format: {extension}"))
}

fn normalize_extension(extension: &str) -> String {
    let trimmed = extension.trim().to_lowercase();
    if trimmed.is_empty() {
        ".bin".into()
    } else if trimmed.starts_with('.') {
        trimmed
    } else {
        format!(".{trimmed}")
    }
}

fn normalize_error(error: &str) -> String {
    let trimmed = error.trim();
    if trimmed.is_empty() {
        "Conversion failed".into()
    } else {
        trimmed.into()
    }
}

fn finalize_conversion(markdown: String) -> MarkitResult {
    if markdown.is_empty() {
        return MarkitResult {
            content: String::new(),
            ok: false,
            error: Some("Conversion produced no output".into()),
        };
    }
    MarkitResult {
        content: markdown,
        ok: true,
        error: None,
    }
}

/// Message of a caught panic payload (`&str` / `String`), else empty.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}
