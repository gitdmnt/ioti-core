//! Responses wire behaviour from omp 19.x: GPT-6.1 Terra's thinking off, GPT-6.2's uncached
//! `instructions` and prefix-bound reasoning items, Codex's developer-message system prompt.

use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;

use super::{Acc, Decoder, Frame, responses};
use crate::catalog::Compat;
use crate::{
    Catalog, Content, Context, Effort, Message, Model, StopReason, StreamOptions, SystemBlock,
    Usage,
};

fn catalog() -> Catalog {
    let dir = tempfile::tempdir().unwrap();
    Catalog::load(&dir.path().join("custom.json")).unwrap()
}

fn row(c: &Catalog, r: &str) -> (Model, Compat) {
    let m = c.get(r).unwrap_or_else(|| panic!("{r} in catalog"));
    let compat = c.compat(&m);
    (m, compat)
}

fn system(text: &str) -> Vec<SystemBlock> {
    vec![SystemBlock {
        text: text.into(),
        cache: None,
    }]
}

fn user(text: &str) -> Message {
    Message::User {
        content: vec![Content::Text { text: text.into() }],
        timestamp: 0,
    }
}

fn assistant(m: &Model, content: Vec<Content>) -> Message {
    Message::Assistant {
        content,
        provider: m.provider.clone(),
        model: m.id.clone(),
        api: m.api.clone(),
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error: None,
        timestamp: 1,
    }
}

fn opts(effort: Option<Effort>) -> StreamOptions {
    StreamOptions {
        reasoning: effort,
        session_id: Some("thread-7".into()),
        ..Default::default()
    }
}

#[test]
fn omp_19_models_are_in_the_catalog() {
    let c = catalog();
    for r in [
        "openai-codex/gpt-6.1-terra",
        "openai-codex/gpt-6.2-astra",
        "openai-codex/gpt-6.2-sol",
        "openai/gpt-6.2-astra",
        "openai/gpt-6.2-sol",
    ] {
        let (m, compat) = row(&c, r);
        assert!(m.reasoning, "{r}");
        // GPT-6.2 binds reasoning to the prefix and never caches `instructions`; 6.1 does neither.
        let v62 = r.contains("6.2");
        assert_eq!(compat.prefix_binding, v62, "{r}");
        assert_eq!(compat.uncached_instructions, v62, "{r}");
    }
    let (m, _) = row(&c, "openai-codex/gpt-6.1-terra");
    assert_eq!(m.api, "openai-codex-responses");
    // The Gemini CLI provider left pi-catalog in omp 19.1.0, Google Antigravity in 19.7.0.
    assert!(c.get("google-gemini-cli/gemini-2.5-pro").is_none());
    assert!(c.get("google-antigravity/claude-opus-5-5").is_none());
}

#[test]
fn terra_thinking_off_sends_none_on_the_api_and_lowest_on_codex() {
    let c = catalog();
    let ctx = Context {
        messages: vec![user("hi")],
        ..Default::default()
    };
    let reasoning = |r: &str| {
        let (m, compat) = row(&c, r);
        responses::body(&m, &compat, &ctx, &opts(Some(Effort::Off)))["reasoning"].clone()
    };
    // The API documents `none` for Terra; `low` was its lowest level, sent before omp 19.1.1.
    assert_eq!(reasoning("openai/gpt-6.1-terra"), json!({"effort": "none"}));
    // Codex keeps the lowest level (and the summary).
    assert_eq!(
        reasoning("openai-codex/gpt-6.1-terra"),
        json!({"effort": "low", "summary": "auto"})
    );
}

#[test]
fn gpt62_system_prompt_goes_as_a_developer_message() {
    let c = catalog();
    let ctx = Context {
        system: system("Be brief."),
        messages: vec![user("hi")],
        ..Default::default()
    };
    let (m, compat) = row(&c, "openai/gpt-6.2-sol");
    let b = responses::body(&m, &compat, &ctx, &opts(None));
    assert!(b.get("instructions").is_none());
    assert_eq!(
        b["input"][0],
        json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Be brief."}]})
    );
    assert_eq!(b["input"][1]["role"], "user");
    // GPT-6.1 caches `instructions`: unchanged.
    let (m, compat) = row(&c, "openai/gpt-6.1-sol");
    let b = responses::body(&m, &compat, &ctx, &opts(None));
    assert_eq!(b["instructions"], "Be brief.");
    assert_eq!(b["input"][0]["role"], "user");
    // Routing fields lead the body.
    let keys: Vec<&String> = b.as_object().unwrap().keys().take(2).collect();
    assert_eq!(keys, ["model", "stream"]);
}

#[test]
fn codex_system_prompt_is_the_tagged_base_instructions_message() {
    let c = catalog();
    let ctx = Context {
        system: system("You are X"),
        messages: vec![user("hi")],
        ..Default::default()
    };
    let (m, compat) = row(&c, "openai-codex/gpt-6.1-sol");
    let b = responses::body(&m, &compat, &ctx, &opts(None));
    assert!(b.get("instructions").is_none());
    // Bun: randomUUIDv5("You are X", randomUUIDv5("thread-7", "oid")).
    assert_eq!(
        b["input"][0],
        json!({
            "id": "msg_a4be268f-15c7-5496-9d9b-bfcea95a45fe",
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": "You are X"}],
            "internal_chat_message_metadata_passthrough": {"content_item_kinds": ["model.base_instructions"]},
        })
    );
}

/// The reasoning item the decoder stores for a response to `body`.
fn decoded_signature(prefix: Option<String>, item: &Value) -> String {
    let (tx, _rx) = unbounded_channel();
    let mut acc = Acc::new(tx, "");
    let mut stream = responses::Stream::new(prefix);
    let frame = Frame {
        data: json!({"type": "response.output_item.done", "output_index": 0, "item": item})
            .to_string(),
    };
    stream.frame(&frame, &mut acc).ok().unwrap();
    match &acc.content[0] {
        Content::Thinking {
            signature: Some(sig),
            ..
        } => sig.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn gpt62_reasoning_after_a_prefix_change_replays_as_text() {
    let c = catalog();
    let (m, compat) = row(&c, "openai/gpt-6.2-sol");
    let item = json!({"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Plan."}], "encrypted_content": "ENC"});
    let first = Context {
        system: system("Memory v1"),
        messages: vec![user("hi")],
        ..Default::default()
    };
    let sent = responses::body(&m, &compat, &first, &opts(Some(Effort::High)));
    let sig = decoded_signature(Some(responses::prefix_hash(&sent)), &item);
    let mut next = first.clone();
    next.messages.push(assistant(
        &m,
        vec![
            Content::Thinking {
                thinking: "Plan.".into(),
                signature: Some(sig),
                redacted: false,
            },
            Content::Text {
                text: "Done.".into(),
            },
        ],
    ));
    next.messages.push(user("more"));

    // Same prefix: the encrypted item goes back verbatim, without the router's tag.
    let b = responses::body(&m, &compat, &next, &opts(Some(Effort::High)));
    let input = b["input"].as_array().unwrap();
    assert_eq!(input[2], item);
    assert_eq!(input[3]["content"][0]["text"], "Done.");

    // A consolidation re-rendered the system prompt: the API would drop the item (`prefix_mismatch`),
    // so its summary goes as text instead.
    next.system = system("Memory v2");
    let b = responses::body(&m, &compat, &next, &opts(Some(Effort::High)));
    let input = b["input"].as_array().unwrap();
    assert!(input.iter().all(|i| i["type"] != "reasoning"), "{b}");
    assert_eq!(input[2]["role"], "assistant");
    assert_eq!(input[2]["content"][0]["text"], "<think>\nPlan.\n</think>");
    assert_eq!(input[3]["content"][0]["text"], "Done.");

    // Items without a tag (older rows, models without the binding) replay as before.
    if let Message::Assistant { content, .. } = &mut next.messages[1] {
        content[0] = Content::Thinking {
            thinking: "Plan.".into(),
            signature: Some(item.to_string()),
            redacted: false,
        };
    }
    let b = responses::body(&m, &compat, &next, &opts(Some(Effort::High)));
    assert_eq!(b["input"][2], item);
}

#[test]
fn only_prefix_bound_models_tag_reasoning_items() {
    let item =
        json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "ENC"});
    let untagged: Value = serde_json::from_str(&decoded_signature(None, &item)).unwrap();
    assert_eq!(untagged, item);
    let tagged: Value =
        serde_json::from_str(&decoded_signature(Some("00ff".into()), &item)).unwrap();
    assert_eq!(tagged["x_router_prefix"], "00ff");
}
