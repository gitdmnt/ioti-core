//! Audio input: which wire APIs take which formats inline, and the documented size limits of the
//! providers that take it. A model takes audio when its catalog `input` lists "audio" and its API takes
//! the format; any other audio goes out as `AUDIO_OMITTED` (`omit_audio`).

#[cfg(test)]
#[path = "audio_tests.rs"]
mod tests;

use crate::{Content, Message, Model};

pub const AUDIO_OMITTED: &str = "[audio omitted: this model does not accept audio]";

/// Gemini API (https://ai.google.dev/gemini-api/docs/audio#supported-formats). agy passes audio on to
/// Gemini (`promptCapabilities.audio` since agy 1.5.27) and documents no list of its own.
const GEMINI: &[&str] = &[
    "audio/wav",
    "audio/mpeg",
    "audio/aiff",
    "audio/aac",
    "audio/ogg",
    "audio/flac",
    "audio/mp4",
    "audio/webm",
    "audio/opus",
];
/// Responses `input_audio` (https://developers.openai.com/api/docs/guides/audio-understanding#formats-and-limits);
/// raw PCM is left out, it needs a sample rate.
const RESPONSES: &[&str] = &[
    "audio/wav",
    "audio/mpeg",
    "audio/mp4",
    "audio/webm",
    "audio/ogg",
];
/// Chat Completions `input_audio.format`: "wav" or "mp3".
const COMPLETIONS: &[&str] = &["audio/wav", "audio/mpeg"];

/// `mime_type` with common aliases folded into the names the lists above use.
pub(crate) fn canonical(mime_type: &str) -> &str {
    match mime_type {
        "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => "audio/wav",
        "audio/mp3" | "audio/mpeg3" | "audio/x-mp3" => "audio/mpeg",
        "audio/x-flac" => "audio/flac",
        "audio/x-aiff" => "audio/aiff",
        "audio/m4a" | "audio/x-m4a" => "audio/mp4",
        "audio/x-aac" | "audio/aacp" => "audio/aac",
        other => other,
    }
}

fn formats(api: &str) -> &'static [&'static str] {
    match api {
        "google-generative-ai" | "google-vertex" | "antigravity-acp" => GEMINI,
        "openai-responses" | "azure-openai-responses" | "openai-codex-responses" => RESPONSES,
        "openai-completions" | "openrouter" => COMPLETIONS,
        // Anthropic Messages, Bedrock Converse through genai and Ollama `/api/chat` take no audio.
        _ => &[],
    }
}

/// Whether `model` takes audio of `mime_type` inline.
pub fn accepts_audio(model: &Model, mime_type: &str) -> bool {
    model.input.iter().any(|i| i == "audio") && formats(&model.api).contains(&canonical(mime_type))
}

/// `Err` with the reason when one recording of `bytes` bytes (and `seconds`, when known) is over what
/// `model`'s provider takes inline. Providers without a documented limit pass.
pub fn check_audio_size(model: &Model, bytes: usize, seconds: Option<f64>) -> Result<(), String> {
    let base64 = bytes.div_ceil(3) * 4;
    let mb = |n: usize| format!("{:.1} MB", n as f64 / 1_000_000.0);
    match model.api.as_str() {
        // https://ai.google.dev/gemini-api/docs/audio#inline-audio
        "google-generative-ai" | "google-vertex" if base64 > 20_000_000 => Err(format!(
            "This audio is {} as base64; the Gemini API takes at most 20 MB of inline data per request.",
            mb(base64)
        )),
        // https://developers.openai.com/api/docs/guides/audio-understanding#formats-and-limits
        "openai-responses" | "azure-openai-responses" | "openai-codex-responses" => {
            if base64 + "data:audio/mpeg;base64,".len() > 50 * 1024 * 1024 {
                Err(format!(
                    "This audio is {} as base64; the Responses API takes at most 50 MiB per inline recording.",
                    mb(base64)
                ))
            } else if seconds.is_some_and(|s| s > 20.0 * 60.0) {
                Err(format!(
                    "This audio is {:.0} minutes long; the Responses API takes recordings of at most 20 minutes.",
                    seconds.unwrap_or_default() / 60.0
                ))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Replaces in `message` each audio part `accepts` refuses with `AUDIO_OMITTED`.
pub(crate) fn omit_audio(message: &mut Message, accepts: impl Fn(&str) -> bool) {
    let (Message::User { content, .. } | Message::ToolResult { content, .. }) = message else {
        return;
    };
    for c in content.iter_mut() {
        if let Content::Audio { mime_type, .. } = c
            && !accepts(mime_type)
        {
            *c = Content::Text {
                text: AUDIO_OMITTED.into(),
            };
        }
    }
}
