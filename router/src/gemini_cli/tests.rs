use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt;
use serde_json::{Value, json};

use super::*;
use crate::auth::testutil::{model, serve};
use crate::{Effort, SystemBlock, ToolDef};

const SSE: &str = concat!(
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Let me \",\"thought\":true}]}}]}}\r\n\r\n",
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"think\",\"thought\":true,\"thoughtSignature\":\"c2lnMQ==\"}]}}]}}\n\n",
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello\"}]}}]}}\n\n",
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\" world\"}]}}]}}\n\n",
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"a.txt\"}},\"thoughtSignature\":\"c2lnMg==\"}]},",
    "\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1000,\"candidatesTokenCount\":50,\"thoughtsTokenCount\":20,\"totalTokenCount\":1070,\"cachedContentTokenCount\":400}}}\n\n",
);

fn auth() -> ResolvedAuth {
    ResolvedAuth {
        bearer: Some("tok".into()),
        project_id: Some("proj-1".into()),
        ..Default::default()
    }
}

fn user(text: &str) -> Message {
    Message::User {
        content: vec![Content::Text { text: text.into() }],
        timestamp: 0,
    }
}

fn ctx() -> Context {
    Context {
        system: vec![SystemBlock {
            text: "be brief".into(),
            cache: None,
        }],
        messages: vec![user("hi")],
        tools: vec![ToolDef {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
        }],
    }
}

async fn collect(s: EventStream) -> Vec<Event> {
    s.collect().await
}

fn done(events: &[Event]) -> (&Message, &RequestMetrics) {
    match events.last().unwrap() {
        Event::Done { message, metrics } | Event::Error { message, metrics } => (message, metrics),
        other => panic!("last event {other:?}"),
    }
}

#[tokio::test]
async fn sse_fixture_to_events_and_message() {
    let (base, log) = serve(Arc::new(|_| (200, "text/event-stream".into(), SSE.into()))).await;
    let m = model("google-gemini-cli", "gemini-2.5-pro", &base);
    let opts = StreamOptions {
        reasoning: Some(Effort::Medium),
        session_id: Some("s1".into()),
        ..Default::default()
    };
    let events = collect(stream(&m, &Compat::default(), &ctx(), &opts, auth())).await;

    assert!(matches!(events[0], Event::Start));
    let thinking: String = events
        .iter()
        .filter_map(|e| {
            if let Event::ThinkingDelta { delta, index: 0 } = e {
                Some(delta.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(thinking, "Let me think");
    let text: String = events
        .iter()
        .filter_map(|e| {
            if let Event::TextDelta { delta, index: 1 } = e {
                Some(delta.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(text, "Hello world");
    assert!(events.iter().any(|e| matches!(e, Event::ToolCallEnd { index: 3, name, arguments, .. } if name == "read" && arguments["path"] == "a.txt")));

    let Event::Done { message, metrics } = events.last().unwrap() else {
        panic!("{:?}", events.last())
    };
    let Message::Assistant {
        content,
        usage,
        stop_reason,
        error,
        provider,
        ..
    } = message
    else {
        panic!()
    };
    assert_eq!(provider, "google-gemini-cli");
    assert_eq!(*stop_reason, StopReason::ToolUse);
    assert!(error.is_none());
    assert_eq!(
        content[..3],
        [
            Content::Thinking {
                thinking: "Let me think".into(),
                signature: Some("c2lnMQ==".into()),
                redacted: false
            },
            Content::Text {
                text: "Hello world".into()
            },
            Content::Thinking {
                thinking: String::new(),
                signature: Some("c2lnMg==".into()),
                redacted: false
            },
        ]
    );
    assert!(matches!(&content[3], Content::ToolCall { name, .. } if name == "read"));
    assert_eq!(
        (usage.input, usage.output, usage.cache_read),
        (600, 70, 400)
    );
    assert!((usage.cost.total - (600.0 * 1.0 + 70.0 * 2.0 + 400.0 * 0.5) / 1e6).abs() < 1e-12);
    assert_eq!(metrics.http_status, Some(200));
    assert_eq!(metrics.retries, 0);

    let reqs = log.lock().unwrap();
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1internal:streamGenerateContent?alt=sse");
    assert!(reqs[0].headers.contains("authorization: bearer tok"));
    let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(body["project"], "proj-1");
    assert_eq!(body["model"], "gemini-2.5-pro");
    assert_eq!(body["request"]["sessionId"], "s1");
    assert_eq!(
        body["request"]["systemInstruction"]["parts"][0]["text"],
        "be brief"
    );
    assert_eq!(
        body["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        8192
    );
    assert!(
        body["request"]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"].is_object()
    );
}

#[tokio::test]
async fn retries_429_using_retry_delay() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (base, _log) = serve(Arc::new(move |_| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            let body = json!({ "error": { "code": 429, "message": "quota", "details": [
                { "@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0.05s" }
            ] } });
            (429, "application/json".into(), body.to_string())
        } else {
            (200, "text/event-stream".into(), SSE.into())
        }
    }))
    .await;
    let m = model("google-gemini-cli", "gemini-2.5-pro", &base);
    let events = collect(stream(
        &m,
        &Compat::default(),
        &ctx(),
        &StreamOptions::default(),
        auth(),
    ))
    .await;
    let (message, metrics) = done(&events);
    assert!(
        matches!(events.last(), Some(Event::Done { .. })),
        "{message:?}"
    );
    assert_eq!(metrics.retries, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn api_and_stream_errors_become_error_events() {
    let (base, _log) = serve(Arc::new(|_| {
        (
            400,
            "application/json".into(),
            json!({ "error": { "message": "bad request field" } }).to_string(),
        )
    }))
    .await;
    let m = model("google-gemini-cli", "gemini-2.5-pro", &base);
    let events = collect(stream(
        &m,
        &Compat::default(),
        &ctx(),
        &StreamOptions::default(),
        auth(),
    ))
    .await;
    let Event::Error {
        message: Message::Assistant {
            error, stop_reason, ..
        },
        metrics,
    } = events.last().unwrap()
    else {
        panic!()
    };
    assert_eq!(*stop_reason, StopReason::Error);
    assert!(
        error
            .as_deref()
            .unwrap()
            .contains("(400): bad request field")
    );
    assert_eq!(metrics.http_status, Some(400));

    let sse = "data: {\"error\":{\"code\":500,\"message\":\"boom\",\"status\":\"INTERNAL\"}}\n\n";
    let (base, _log) = serve(Arc::new(move |_| {
        (200, "text/event-stream".into(), sse.into())
    }))
    .await;
    let m = model("google-gemini-cli", "gemini-2.5-pro", &base);
    let events = collect(stream(
        &m,
        &Compat::default(),
        &ctx(),
        &StreamOptions::default(),
        auth(),
    ))
    .await;
    let (Message::Assistant { error, .. }, _) = done(&events) else {
        panic!()
    };
    assert!(error.as_deref().unwrap().contains("boom (INTERNAL)"));

    let truncated =
        "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi\"}]}}]}}\n\n";
    let (base, _log) = serve(Arc::new(move |_| {
        (200, "text/event-stream".into(), truncated.into())
    }))
    .await;
    let m = model("google-gemini-cli", "gemini-2.5-pro", &base);
    let events = collect(stream(
        &m,
        &Compat::default(),
        &ctx(),
        &StreamOptions::default(),
        auth(),
    ))
    .await;
    let (Message::Assistant { error, content, .. }, _) = done(&events) else {
        panic!()
    };
    assert!(
        error
            .as_deref()
            .unwrap()
            .contains("without a finish reason")
    );
    assert_eq!(content, &vec![Content::Text { text: "Hi".into() }]);
}

#[tokio::test]
async fn missing_project_and_cancel() {
    let m = model("google-gemini-cli", "gemini-2.5-pro", "http://127.0.0.1:9");
    let no_project = ResolvedAuth {
        bearer: Some("t".into()),
        ..Default::default()
    };
    let events = collect(stream(
        &m,
        &Compat::default(),
        &ctx(),
        &StreamOptions::default(),
        no_project,
    ))
    .await;
    let (Message::Assistant { error, .. }, _) = done(&events) else {
        panic!()
    };
    assert!(error.as_deref().unwrap().contains("log in again"));

    let token = CancellationToken::new();
    token.cancel();
    let opts = StreamOptions {
        cancel: Some(token),
        ..Default::default()
    };
    let events = collect(stream(&m, &Compat::default(), &ctx(), &opts, auth())).await;
    let (Message::Assistant { stop_reason, .. }, _) = done(&events) else {
        panic!()
    };
    assert_eq!(*stop_reason, StopReason::Aborted);
}

#[test]
fn replays_signatures_and_merges_tool_results() {
    let m = model("google-gemini-cli", "gemini-3.1-pro-preview", "");
    let assistant = |content: Vec<Content>, model_id: &str| Message::Assistant {
        content,
        provider: "google-gemini-cli".into(),
        model: model_id.into(),
        api: "google-gemini-cli".into(),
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

#[test]
fn antigravity_envelope_and_schema() {
    let m = model(
        "google-antigravity",
        "claude-sonnet-4-6",
        "https://daily-cloudcode-pa.googleapis.com",
    );
    let mut c = ctx();
    c.tools[0].parameters = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "path": { "type": ["string", "null"], "minLength": 1 },
            "mode": { "const": "r" },
            "opt": { "anyOf": [{ "type": "null" }, { "type": "integer", "minimum": 0 }] },
        },
    });
    let opts = StreamOptions {
        max_tokens: Some(100_000),
        reasoning: Some(Effort::High),
        ..Default::default()
    };
    let body = build_request(&m, &Compat::default(), &c, &opts, "proj");
    assert_eq!(body["userAgent"], "antigravity");
    assert_eq!(body["project"], "proj");
    assert!(body["requestId"].as_str().unwrap().starts_with("agent/"));
    let req = &body["request"];
    assert_eq!(req["systemInstruction"]["role"], "user");
    assert_eq!(
        req["toolConfig"]["functionCallingConfig"]["mode"],
        "VALIDATED"
    );
    assert_eq!(req["labels"]["used_claude"], "true");
    assert_eq!(req["generationConfig"]["maxOutputTokens"], 64_000);
    assert!(
        req["generationConfig"]["thinkingConfig"]["thinkingBudget"]
            .as_u64()
            .unwrap()
            < 64_000
    );
    assert!(req["sessionId"].as_str().unwrap().starts_with('-'));
    assert_eq!(
        req["sessionId"],
        build_request(&m, &Compat::default(), &c, &opts, "proj")["request"]["sessionId"],
        "stable per conversation"
    );
    let params = &req["tools"][0]["functionDeclarations"][0]["parameters"];
    assert_eq!(
        *params,
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "mode": { "enum": ["r"] },
                "opt": { "type": "integer" },
            },
        })
    );
    // Gemini 3 on antigravity uses thinkingLevel (the fallback ladder; bundled rows carry their own).
    let mut g = model("google-antigravity", "gemini-3.1-pro", "");
    g.api = "google-gemini-cli".into();
    let body = build_request(
        &g,
        &Compat::default(),
        &ctx(),
        &StreamOptions {
            reasoning: Some(Effort::Low),
            ..Default::default()
        },
        "p",
    );
    assert_eq!(
        body["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "LOW"
    );
    assert_eq!(body["request"]["labels"]["used_non_gemini_model"], "false");
}
