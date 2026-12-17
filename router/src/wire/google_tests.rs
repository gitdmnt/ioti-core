use serde_json::json;

use super::*;
use crate::auth::testutil::model;
use crate::{StopReason, Usage};

fn user(text: &str) -> Message {
    Message::User {
        content: vec![Content::Text { text: text.into() }],
        timestamp: 0,
    }
}

#[test]
fn replays_signatures_and_merges_tool_results() {
    let m = model("google", "gemini-3.1-pro-preview", "");
    let assistant = |content: Vec<Content>, model_id: &str| Message::Assistant {
        content,
        provider: "google".into(),
        model: model_id.into(),
        api: "google-generative-ai".into(),
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        error: None,
        timestamp: 0,
    };
    let call = |id: &str| Content::ToolCall {
        id: id.into(),
        name: "read".into(),
        arguments: json!({ "path": id }),
    };
    let result = |id: &str| Message::ToolResult {
        tool_call_id: id.into(),
        tool_name: "read".into(),
        content: vec![Content::Text {
            text: format!("out {id}"),
        }],
        is_error: id == "b",
        timestamp: 0,
    };
    let ctx = Context {
        messages: vec![
            user("go"),
            assistant(
                vec![
                    Content::Thinking {
                        thinking: "plan".into(),
                        signature: Some("c2lnMQ==".into()),
                        redacted: false,
                    },
                    Content::Thinking {
                        thinking: String::new(),
                        signature: Some("c2lnMg==".into()),
                        redacted: false,
                    },
                    call("a"),
                    call("b"),
                ],
                "gemini-3.1-pro-preview",
            ),
            result("a"),
            result("b"),
            assistant(
                vec![
                    Content::Thinking {
                        thinking: "other".into(),
                        signature: Some("eA==".into()),
                        redacted: false,
                    },
                    call("c"),
                ],
                "gemini-2.5-flash",
            ),
            result("c"),
        ],
        ..Default::default()
    };
    let contents = convert_messages(&m, &ctx);
    assert_eq!(contents.len(), 5);
    let model_parts = contents[1]["parts"].as_array().unwrap();
    assert_eq!(
        model_parts[0],
        json!({ "thought": true, "text": "plan", "thoughtSignature": "c2lnMQ==" })
    );
    assert_eq!(model_parts[1]["thoughtSignature"], "c2lnMg==");
    assert_eq!(model_parts[1]["functionCall"]["name"], "read");
    assert!(
        model_parts[2].get("thoughtSignature").is_none(),
        "secondary parallel calls stay unsigned"
    );
    let responses = contents[2]["parts"].as_array().unwrap();
    assert_eq!(responses.len(), 2, "parallel results share one user turn");
    assert_eq!(
        responses[1]["functionResponse"]["response"],
        json!({ "error": "out b" })
    );
    // Another model's thinking is dropped; its first call gets the bypass sentinel.
    let other = contents[3]["parts"].as_array().unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0]["thoughtSignature"], SKIP_THOUGHT_SIGNATURE);
}
