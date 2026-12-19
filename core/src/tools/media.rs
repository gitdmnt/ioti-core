//! What `read` makes of a file that is not text, told by its first bytes (the extension only
//! separates M4A from other MP4): an image inline, resized as `web_fetch` does; a PDF as text through
//! `web_fetch`'s converter; audio inline with what its header tells, or that alone for a model that
//! takes no audio.

use std::io::Cursor;
use std::path::Path;

use base64::Engine;
use ioti_router::{Content, Model};
use ioti_web::fetch::binary::{
    MAX_INLINE_IMAGE_OUTPUT_BYTES, MAX_INLINE_IMAGE_SOURCE_BYTES, format_dimension_note,
    resize_image,
};
use ioti_web::fetch::format_bytes;
use lofty::file::{AudioFile, FileType};
use tokio_util::sync::CancellationToken;

use crate::agent::ToolOutput;

pub(super) enum Media {
    /// Its MIME type.
    Image(&'static str),
    Pdf,
    Audio(Audio),
}

/// An audio file's format and what its header tells (`None`: not in the header).
#[derive(Debug, PartialEq)]
pub(super) struct Audio {
    pub name: &'static str,
    pub mime_type: &'static str,
    pub seconds: Option<f64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    pub bit_depth: Option<u8>,
    pub kbps: Option<u32>,
}

/// The kind of media `bytes` hold; `None` for text and other binary files.
pub(super) fn sniff(bytes: &[u8], path: &Path) -> Option<Media> {
    if let Some(mime) = ioti_router::sniff_image(bytes) {
        return Some(Media::Image(mime));
    }
    if bytes.starts_with(b"%PDF-") {
        return Some(Media::Pdf);
    }
    // Text is never audio: MPEG frame syncs start with 0xFF and every container has binary fields.
    if looks_like_text(bytes) {
        return None;
    }
    audio(bytes, path).map(Media::Audio)
}

/// The first 8 KiB are UTF-8 (a character cut at the end aside) without NUL.
pub(super) fn looks_like_text(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8192)];
    !head.contains(&0)
        && match std::str::from_utf8(head) {
            Ok(_) => true,
            Err(e) => e.error_len().is_none(),
        }
}

fn audio(bytes: &[u8], path: &Path) -> Option<Audio> {
    let probe = lofty::probe::Probe::new(Cursor::new(bytes))
        .options(
            lofty::config::ParseOptions::new()
                .read_tags(false)
                .read_cover_art(false),
        )
        .guess_file_type()
        .ok()?;
    let (name, mime_type) = match probe.file_type()? {
        FileType::Wav => ("WAV", "audio/wav"),
        FileType::Mpeg => ("MP3", "audio/mpeg"),
        FileType::Flac => ("FLAC", "audio/flac"),
        FileType::Vorbis => ("Ogg Vorbis", "audio/ogg"),
        FileType::Opus => ("Ogg Opus", "audio/ogg"),
        FileType::Speex => ("Ogg Speex", "audio/ogg"),
        FileType::Aac => ("AAC", "audio/aac"),
        FileType::Aiff => ("AIFF", "audio/aiff"),
        // MP4 also holds video: audio only by an audio brand or an audio file name.
        FileType::Mp4 if m4a(bytes, path) => ("M4A", "audio/mp4"),
        FileType::Ape => ("Monkey's Audio", "audio/ape"),
        FileType::WavPack => ("WavPack", "audio/wavpack"),
        FileType::Mpc => ("Musepack", "audio/musepack"),
        FileType::Dsf => ("DSF", "audio/dsf"),
        FileType::Dff => ("DSDIFF", "audio/dff"),
        _ => return None,
    };
    let file = probe.read().ok()?;
    let p = file.properties();
    let duration = p.duration().as_secs_f64();
    Some(Audio {
        name,
        mime_type,
        seconds: (duration > 0.0).then_some(duration),
        sample_rate: p.sample_rate().filter(|r| *r > 0),
        channels: p.channels().filter(|c| *c > 0),
        bit_depth: p.bit_depth().filter(|b| *b > 0),
        kbps: p.audio_bitrate().filter(|b| *b > 0),
    })
}

fn m4a(bytes: &[u8], path: &Path) -> bool {
    let brand = bytes.get(8..12).unwrap_or_default();
    matches!(brand, b"M4A " | b"M4B " | b"M4P ")
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| ["m4a", "m4b"].iter().any(|m| e.eq_ignore_ascii_case(m)))
}

impl Audio {
    /// `WAV audio (audio/wav), 3.2 s, 44100 Hz, 2 channels, 16-bit, 1411 kbps, 551.3KB`.
    fn describe(&self, size: usize) -> String {
        let mut parts = vec![format!("{} audio ({})", self.name, self.mime_type)];
        if let Some(s) = self.seconds {
            let whole = s.round() as u64;
            parts.push(if whole >= 60 {
                format!("{s:.1} s ({}:{:02})", whole / 60, whole % 60)
            } else {
                format!("{s:.1} s")
            });
        }
        if let Some(r) = self.sample_rate {
            parts.push(format!("{r} Hz"));
        }
        if let Some(c) = self.channels {
            parts.push(format!("{c} channel{}", if c == 1 { "" } else { "s" }));
        }
        if let Some(b) = self.bit_depth {
            parts.push(format!("{b}-bit"));
        }
        if let Some(k) = self.kbps {
            parts.push(format!("{k} kbps"));
        }
        parts.push(format_bytes(size));
        parts.join(", ")
    }
}

/// The image inline, resized as `web_fetch` does, after a line naming it.
pub(super) async fn image(bytes: Vec<u8>, mime: &str, shown: &str) -> ToolOutput {
    if bytes.len() > MAX_INLINE_IMAGE_SOURCE_BYTES {
        return ToolOutput::error(format!(
            "`{shown}` is a {mime} image of {}, over the {} an image read inline may be.",
            format_bytes(bytes.len()),
            format_bytes(MAX_INLINE_IMAGE_SOURCE_BYTES)
        ));
    }
    let size = bytes.len();
    let resized =
        tokio::task::spawn_blocking(move || resize_image(&bytes, MAX_INLINE_IMAGE_OUTPUT_BYTES))
            .await
            .ok()
            .flatten();
    let Some(resized) = resized else {
        return ToolOutput::error(format!(
            "`{shown}` starts like a {mime} image but cannot be decoded."
        ));
    };
    if resized.buffer.len() > MAX_INLINE_IMAGE_OUTPUT_BYTES {
        return ToolOutput::error(format!(
            "`{shown}` is still {} after resizing, over the {} an inline image may be.",
            format_bytes(resized.buffer.len()),
            format_bytes(MAX_INLINE_IMAGE_OUTPUT_BYTES)
        ));
    }
    let mut text = format!(
        "[{shown}] {mime} image, {}x{}, {}",
        resized.original_width,
        resized.original_height,
        format_bytes(size)
    );
    if let Some(note) = format_dimension_note(&resized) {
        text.push('\n');
        text.push_str(&note);
    }
    ToolOutput {
        content: vec![
            Content::Text { text },
            Content::Image {
                mime_type: resized.mime_type,
                data: base64::engine::general_purpose::STANDARD.encode(&resized.buffer),
            },
        ],
        is_error: false,
    }
}

/// The text of a PDF (`web_fetch`'s converter), or why there is none.
pub(super) async fn pdf_text(
    bytes: &[u8],
    shown: &str,
    cancel: &CancellationToken,
) -> Result<String, ToolOutput> {
    let converted = ioti_web::markit::convert_bytes(bytes, ".pdf", cancel)
        .await
        .map_err(|_| ToolOutput::error("Cancelled."))?;
    if !converted.ok {
        return Err(ToolOutput::error(format!(
            "Cannot convert the PDF `{shown}` to text: {}.",
            converted.error.unwrap_or_else(|| "unknown error".into())
        )));
    }
    Ok(converted.content)
}

/// The audio's properties, then the audio itself when `model` takes its format (an unknown model is
/// assumed to); otherwise `AUDIO_OMITTED`. `Err` when the provider takes no recording this large.
pub(super) fn audio_output(
    bytes: &[u8],
    info: &Audio,
    shown: &str,
    model: Option<&Model>,
) -> ToolOutput {
    let mut text = format!("[{shown}] {}", info.describe(bytes.len()));
    let takes = model.is_none_or(|m| ioti_router::accepts_audio(m, info.mime_type));
    if !takes {
        let audio_model = model.is_some_and(|m| m.input.iter().any(|i| i == "audio"));
        text.push('\n');
        text.push_str(&if audio_model {
            format!(
                "[audio omitted: this model does not accept {} audio]",
                info.mime_type
            )
        } else {
            ioti_router::AUDIO_OMITTED.to_owned()
        });
        return ToolOutput::text(text);
    }
    if let Some(m) = model
        && let Err(e) = ioti_router::check_audio_size(m, bytes.len(), info.seconds)
    {
        return ToolOutput::error(format!("Cannot send `{shown}` to this model. {e}"));
    }
    ToolOutput {
        content: vec![
            Content::Text { text },
            Content::Audio {
                mime_type: info.mime_type.into(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            },
        ],
        is_error: false,
    }
}
