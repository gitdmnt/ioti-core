use serde_json::{Value, json};

use super::*;
use crate::catalog::Compat;
use crate::{Context, StopReason, StreamOptions, Usage};

const WAV: &str = "UklGRg==";

fn model(provider: &str, id: &str, api: &str, audio: bool) -> Model {
    let mut input = vec!["text".to_owned(), "image".to_owned()];
    if audio {
        input.push("audio".into());
    }
    Model {
        api: api.into(),
        input,
        ..crate::auth::testutil::model(provider, id, "http://localhost/v1")
    }
}

fn audio(mime_type: &str) -> Content {
    Content::Audio {
        mime_type: mime_type.into(),
        data: WAV.into(),
    }
}

/// A user message with audio, then a `read` call whose result carries audio.
fn ctx(mime_type: &str) -> Context {
    Context {
        messages: vec![
            Message::User {
                content: vec![
                    Content::Text {
                        text: "listen".into(),
                    },
                    audio(mime_type),
                ],
                timestamp: 1,
            },
            Message::Assistant {
                content: vec![Content::ToolCall {
                    id: "call1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.wav"}),
                }],
                provider: "x".into(),
                model: "x".into(),
                api: "x".into(),
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error: None,
                timestamp: 2,
            },
            Message::ToolResult {
                tool_call_id: "call1".into(),
                tool_name: "read".into(),
                content: vec![
                    Content::Text {
                        text: "[a.wav] WAV audio (audio/wav), 1.0 s".into(),
                    },
                    audio(mime_type),
                ],
                is_error: false,
                timestamp: 3,
            },
        ],
        ..Default::default()
    }
}

fn opts() -> StreamOptions {
    StreamOptions::default()
}

/// Every string in `v`, depth first.
fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().flat_map(strings).collect(),
        Value::Object(o) => o.values().flat_map(strings).collect(),
        _ => Vec::new(),
    }
}

fn omitted_twice(body: &Value) {
    let all = strings(body);
    assert_eq!(
        all.iter().filter(|s| s.contains(AUDIO_OMITTED)).count(),
        2,
        "{body:#}"
    );
    assert!(!all.iter().any(|s| s.contains(WAV)), "{body:#}");
}

#[test]
fn stored_histories_without_audio_still_load_and_audio_round_trips() {
    // A row written before `Content::Audio` existed.
    let old = r#"{"role":"tool_result","tool_call_id":"c","tool_name":"read","content":[{"type":"text","text":"hi"},{"type":"image","mime_type":"image/png","data":"AAAA"}],"is_error":false,"timestamp":5}"#;
    let message: Message = serde_json::from_str(old).unwrap();
    assert!(matches!(
        &message,
        Message::ToolResult { content, .. } if matches!(content[1], Content::Image { .. })
    ));
    assert_eq!(serde_json::to_string(&message).unwrap(), old);
    let new = audio("audio/wav");
    let json = serde_json::to_value(&new).unwrap();
    assert_eq!(
        json,
        json!({"type": "audio", "mime_type": "audio/wav", "data": WAV})
    );
    assert_eq!(serde_json::from_value::<Content>(json).unwrap(), new);
}

#[test]
fn audio_goes_only_to_models_and_formats_that_take_it() {
    let gemini = model("google", "gemini-3.5-flash", "google-generative-ai", true);
    assert!(accepts_audio(&gemini, "audio/flac"));
    assert!(accepts_audio(&gemini, "audio/x-m4a"));
    assert!(!accepts_audio(
        &model("google", "gemini-3.5-flash", "google-generative-ai", false),
        "audio/wav"
    ));
    let chat = model("openai", "gpt-audio", "openai-completions", true);
    assert!(accepts_audio(&chat, "audio/mp3"));
    assert!(!accepts_audio(&chat, "audio/flac"));
    let responses = model("openai", "gpt-6.3-astra", "openai-responses", true);
    assert!(accepts_audio(&responses, "audio/mp4"));
    assert!(!accepts_audio(&responses, "audio/aac"));
    // The catalog cannot make these take audio: their APIs have no audio input.
    for api in [
        "anthropic-messages",
        "bedrock-converse-stream",
        "ollama-chat",
    ] {
        assert!(
            !accepts_audio(&model("x", "y", api, true), "audio/wav"),
            "{api}"
        );
    }
}

#[test]
fn oversized_audio_is_refused_with_the_provider_limit() {
    let gemini = model("google", "gemini-3.5-flash", "google-generative-ai", true);
    assert!(check_audio_size(&gemini, 14_000_000, None).is_ok());
    let e = check_audio_size(&gemini, 16_000_000, None).unwrap_err();
    assert!(e.contains("20 MB"), "{e}");
    let responses = model("openai", "gpt-6.3-astra", "openai-responses", true);
    assert!(check_audio_size(&responses, 30 * 1024 * 1024, Some(600.0)).is_ok());
    assert!(
        check_audio_size(&responses, 40 * 1024 * 1024, None)
            .unwrap_err()
            .contains("50 MiB")
    );
    assert!(
        check_audio_size(&responses, 1_000_000, Some(1300.0))
            .unwrap_err()
            .contains("20 minutes")
    );
    let agy = model("antigravity-cli", "gemini-4-neon", "antigravity-acp", true);
    assert!(check_audio_size(&agy, 100_000_000, Some(9000.0)).is_ok());
}

#[test]
fn gemini_takes_audio_inline_and_in_function_responses() {
    let m = model("google", "gemini-3.5-flash", "google-generative-ai", true);
    let body = super::super::google::body(&m, &Compat::default(), &ctx("audio/mp4"), &opts());
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(
        contents[0]["parts"][1],
        json!({"inlineData": {"mimeType": "audio/m4a", "data": WAV}})
    );
    let response = &contents[2]["parts"][0]["functionResponse"];
    assert_eq!(
        response["parts"],
        json!([{"inlineData": {"mimeType": "audio/m4a", "data": WAV}}])
    );
    assert_eq!(
        response["response"]["output"],
        "[a.wav] WAV audio (audio/wav), 1.0 s"
    );
    assert_eq!(contents.len(), 3);

    // Gemini 2 takes no media in function responses: the audio follows as a user turn.
    let old = model("google", "gemini-2.5-flash", "google-generative-ai", true);
    let body = super::super::google::body(&old, &Compat::default(), &ctx("audio/wav"), &opts());
    let contents = body["contents"].as_array().unwrap();
    assert!(contents[2]["parts"][0]["functionResponse"]["parts"].is_null());
    assert_eq!(
        contents[3],
        json!({"role": "user", "parts": [{"text": "Tool result media:"}, {"inlineData": {"mimeType": "audio/wav", "data": WAV}}]})
    );

    let text_only = model("google", "gemini-3.5-flash", "google-generative-ai", false);
    omitted_twice(&super::super::google::body(
        &text_only,
        &Compat::default(),
        &ctx("audio/wav"),
        &opts(),
    ));
}

#[test]
fn responses_take_audio_in_user_messages_and_tool_output() {
    let m = model("openai", "gpt-6.3-astra", "openai-responses", true);
    let body = super::super::responses::body(&m, &Compat::default(), &ctx("audio/wav"), &opts());
    let input = body["input"].as_array().unwrap();
    let wav = json!({"type": "input_audio", "audio_url": format!("data:audio/wav;base64,{WAV}")});
    assert_eq!(input[0]["content"][1], wav);
    let output = input
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap();
    assert_eq!(
        output["output"],
        json!([{"type": "input_text", "text": "[a.wav] WAV audio (audio/wav), 1.0 s"}, wav])
    );

    // FLAC is not among the Responses formats.
    omitted_twice(&super::super::responses::body(
        &m,
        &Compat::default(),
        &ctx("audio/flac"),
        &opts(),
    ));
    let text_only = model("openai", "gpt-6.2", "openai-responses", false);
    omitted_twice(&super::super::responses::body(
        &text_only,
        &Compat::default(),
        &ctx("audio/wav"),
        &opts(),
    ));
}

#[test]
fn chat_completions_send_tool_audio_after_the_tool_message() {
    let m = model("openai", "gpt-audio", "openai-completions", true);
    let body = super::super::completions::body(&m, &Compat::default(), &ctx("audio/mpeg"), &opts());
    let messages = body["messages"].as_array().unwrap();
    let mp3 = json!({"type": "input_audio", "input_audio": {"data": WAV, "format": "mp3"}});
    assert_eq!(messages[0]["content"][1], mp3);
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(
        messages[2]["content"],
        "[a.wav] WAV audio (audio/wav), 1.0 s"
    );
    assert_eq!(
        messages[3],
        json!({"role": "user", "content": [{"type": "text", "text": "Audio from the tool results above:"}, mp3]})
    );
    omitted_twice(&super::super::completions::body(
        &m,
        &Compat::default(),
        &ctx("audio/flac"),
        &opts(),
    ));
}

#[test]
fn providers_without_audio_input_get_the_note() {
    let claude = model("anthropic", "claude-opus-5-5", "anthropic-messages", true);
    omitted_twice(&super::super::anthropic::body(
        &claude,
        &Compat::default(),
        &ctx("audio/wav"),
        &opts(),
        false,
    ));
    let ollama = model("ollama", "llava", "ollama-chat", true);
    omitted_twice(&super::super::ollama::body(
        &ollama,
        &Compat::default(),
        &ctx("audio/wav"),
        &opts(),
    ));
    // Bedrock goes through genai, from the same transformed history.
    let nova = model("amazon-bedrock", "nova", "bedrock-converse-stream", true);
    let history = super::super::transform::transform_messages(
        &ctx("audio/wav").messages,
        &nova,
        &Compat::default(),
    );
    assert!(history.iter().all(|m| {
        match m {
            Message::User { content, .. } | Message::ToolResult { content, .. } => {
                !content.iter().any(|c| matches!(c, Content::Audio { .. }))
                    && content
                        .iter()
                        .any(|c| matches!(c, Content::Text { text } if text == AUDIO_OMITTED))
            }
            Message::Assistant { .. } => true,
        }
    }));
}

#[test]
fn bundled_gemini_rows_take_audio() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = crate::Catalog::load(&dir.path().join("custom.json")).unwrap();
    for (provider, id, takes) in [
        ("google", "gemini-3.5-flash", true),
        ("google-vertex", "gemini-4-neon", true),
        ("antigravity-cli", "gemini-4-neon", true),
        ("google", "gemini-3.1-flash-image", false),
        ("antigravity-cli", "claude-opus-5-5", false),
        ("openai", "gpt-6.3-astra", true),
    ] {
        let m = catalog.get(&format!("{provider}/{id}")).unwrap();
        assert_eq!(accepts_audio(&m, "audio/wav"), takes, "{provider}/{id}");
    }
}
