use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::wire::{
    Protocol, completions_body, now_ms, protocol, rate_limit_headers, retry_after, target,
    transform_messages,
};
use crate::{
    CacheTtl, Cost, Effort, Message, ModelCost, RequestMetrics, ToolDef, Usage, model_ref,
};

// region: helpers

fn model(provider: &str, id: &str, api: &str, base_url: &str) -> Model {
    Model {
        provider: provider.into(),
        id: id.into(),
        name: id.into(),
        api: api.into(),
        base_url: base_url.into(),
        reasoning: false,
        input: vec!["text".into()],
        cost: ModelCost {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        },
        context_window: 200_000,
        max_tokens: 64_000,
        headers: BTreeMap::new(),
        kind: None,
    }
}

fn user(text: &str) -> Message {
    Message::User {
        content: vec![Content::Text { text: text.into() }],
        timestamp: 1,
    }
}

fn assistant(provider: &str, api: &str, content: Vec<Content>, stop_reason: StopReason) -> Message {
    Message::Assistant {
        content,
        provider: provider.into(),
        model: "m".into(),
        api: api.into(),
        usage: Usage::default(),
        stop_reason,
        error: None,
        timestamp: 2,
    }
}

fn tool_result(id: &str, text: &str) -> Message {
    Message::ToolResult {
        tool_call_id: id.into(),
        tool_name: "get_weather".into(),
        content: vec![Content::Text { text: text.into() }],
        is_error: false,
        timestamp: 3,
    }
}

fn call(id: &str) -> Content {
    Content::ToolCall {
        id: id.into(),
        name: "get_weather".into(),
        arguments: json!({"city": "Paris"}),
    }
}

fn weather_ctx() -> Context {
    Context {
        system: vec![SystemBlock {
            text: "You are helpful.".into(),
            cache: Some(CacheTtl::Long),
        }],
        messages: vec![user("Weather in Paris?")],
        tools: vec![ToolDef {
            name: "get_weather".into(),
            description: "Current weather".into(),
            parameters: json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
        }],
    }
}

#[derive(Debug)]
struct Recorded {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

/// (status, response headers, body)
type Canned = (u16, Vec<(&'static str, &'static str)>, String);

/// Local HTTP/1.1 server answering each connection with the next canned response.
async fn serve(responses: Vec<Canned>) -> (String, Arc<Mutex<Vec<Recorded>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (status, headers, body) in responses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let header_end = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let mut lines = head.split("\r\n");
            let path = lines.next().unwrap().split(' ').nth(1).unwrap().to_string();
            let req_headers: BTreeMap<String, String> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let len: usize = req_headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let req_body =
                serde_json::from_slice(&buf[header_end..header_end + len]).unwrap_or(Value::Null);
            log.lock().unwrap().push(Recorded {
                path,
                headers: req_headers,
                body: req_body,
            });

            let mut resp = format!(
                "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n",
                body.len()
            );
            let content_type = if status == 200 {
                "text/event-stream"
            } else {
                "application/json"
            };
            resp.push_str(&format!("Content-Type: {content_type}\r\n"));
            for (k, v) in headers {
                resp.push_str(&format!("{k}: {v}\r\n"));
            }
            resp.push_str("\r\n");
            resp.push_str(&body);
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        }
    });
    (base, seen)
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

fn named_sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn run_stream(
    model: &Model,
    ctx: &Context,
    opts: &StreamOptions,
    auth: ResolvedAuth,
) -> EventStream {
    run_stream_with(model, Compat::default(), ctx, opts, auth)
}

fn run_stream_with(
    model: &Model,
    compat: Compat,
    ctx: &Context,
    opts: &StreamOptions,
    auth: ResolvedAuth,
) -> EventStream {
    drive(produce(
        model.clone(),
        compat,
        ctx.clone(),
        opts.clone(),
        async move { Ok(auth) },
    ))
}

fn has_signature(content: &[Content], sig: &str) -> bool {
    content
        .iter()
        .any(|c| matches!(c, Content::Thinking { signature: Some(s), .. } if s == sig))
}

async fn collect(stream: EventStream) -> Vec<Event> {
    stream.collect().await
}

fn key(k: &str) -> ResolvedAuth {
    ResolvedAuth {
        api_key: Some(k.into()),
        ..Default::default()
    }
}

/// Final message of a successful stream plus checks shared by all providers.
fn done(events: &[Event]) -> (Vec<Content>, Usage, StopReason, RequestMetrics) {
    assert!(matches!(events.first(), Some(Event::Start)), "{events:?}");
    let Some(Event::Done {
        message:
            Message::Assistant {
                content,
                usage,
                stop_reason,
                ..
            },
        metrics,
    }) = events.last()
    else {
        panic!("no Done: {events:?}")
    };
    // Every delta index points at the content block of the matching kind.
    for ev in events {
        match ev {
            Event::TextDelta { index, .. } => {
                assert!(matches!(content[*index], Content::Text { .. }))
            }
            Event::ThinkingDelta { index, .. } => {
                assert!(matches!(content[*index], Content::Thinking { .. }))
            }
            Event::ToolCallStart { index, .. }
            | Event::ToolCallDelta { index, .. }
            | Event::ToolCallEnd { index, .. } => {
                assert!(matches!(content[*index], Content::ToolCall { .. }))
            }
            _ => {}
        }
    }
    (content.clone(), *usage, *stop_reason, metrics.clone())
}

fn tool_end(events: &[Event]) -> (String, String, Value) {
    events
        .iter()
        .find_map(|e| match e {
            Event::ToolCallEnd {
                id,
                name,
                arguments,
                ..
            } => Some((id.clone(), name.clone(), arguments.clone())),
            _ => None,
        })
        .expect("ToolCallEnd")
}

fn text_of(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-12, "{a} != {b}");
}

// endregion

#[test]
fn api_mapping() {
    let cases = [
        ("openai-completions", Some(Protocol::Completions)),
        ("openrouter", Some(Protocol::Completions)),
        ("anthropic-messages", Some(Protocol::Anthropic)),
        ("openai-responses", Some(Protocol::Responses)),
        ("azure-openai-responses", Some(Protocol::Responses)),
        ("openai-codex-responses", Some(Protocol::Responses)),
        ("bedrock-converse-stream", Some(Protocol::Bedrock)),
        ("google-generative-ai", Some(Protocol::Google)),
        ("google-vertex", Some(Protocol::Google)),
        ("ollama-chat", Some(Protocol::Ollama)),
        ("antigravity-acp", None),
        ("cursor-agent", None),
    ];
    for (api, expected) in cases {
        assert_eq!(protocol(api), expected, "{api}");
    }
}

#[test]
fn targets_endpoint_and_auth() {
    let url_headers = |m: &Model, auth: &ResolvedAuth| {
        let ep = target(m, &Compat::default(), auth).unwrap();
        (ep.url, ep.headers)
    };
    let codex = model(
        "openai-codex",
        "gpt-5",
        "openai-codex-responses",
        "https://chatgpt.com/backend-api",
    );
    let (url, h) = url_headers(
        &codex,
        &ResolvedAuth {
            bearer: Some("tok".into()),
            ..Default::default()
        },
    );
    assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");
    assert_eq!(h["authorization"], "Bearer tok");
    let auth = ResolvedAuth {
        bearer: Some("t".into()),
        base_url: Some("https://chatgpt.com/backend-api/codex".into()),
        ..Default::default()
    };
    assert_eq!(
        url_headers(&codex, &auth).0,
        "https://chatgpt.com/backend-api/codex/responses"
    );

    let mut claude = model(
        "anthropic",
        "claude",
        "anthropic-messages",
        "https://api.anthropic.com",
    );
    claude.headers.insert("X-Model".into(), "1".into());
    let oauth = ResolvedAuth {
        bearer: Some("oat".into()),
        headers: [("X-Model".to_string(), "2".to_string())].into(),
        ..Default::default()
    };
    let (url, h) = url_headers(&claude, &oauth);
    assert_eq!(url, "https://api.anthropic.com/v1/messages");
    assert_eq!(h["authorization"], "Bearer oat");
    assert!(!h.contains_key("x-api-key"));
    assert_eq!(h["x-model"], "2");
    assert_eq!(h["anthropic-version"], "2023-06-01");

    let azure = model(
        "azure",
        "gpt-5",
        "azure-openai-responses",
        "https://r.openai.azure.com/openai/v1/",
    );
    let (url, h) = url_headers(&azure, &key("az"));
    assert!(
        url.starts_with("https://r.openai.azure.com/openai/v1/responses?api-version="),
        "{url}"
    );
    assert_eq!(h["api-key"], "az");

    let mut routed = model(
        "x",
        "local-id",
        "openai-completions",
        "http://localhost:1234/v1",
    );
    let compat = Compat {
        request_model_id: Some("wire-id".into()),
        ..Default::default()
    };
    let body = completions_body(&routed, &compat, &weather_ctx(), &StreamOptions::default());
    assert_eq!(body["model"], "wire-id");
    routed.api = "cursor-agent".into();
    assert!(
        target(&routed, &compat, &ResolvedAuth::default())
            .err()
            .unwrap()
            .contains("cursor-agent")
    );
}

#[test]
fn transform_drops_foreign_thinking_and_keeps_own() {
    let thinking = Content::Thinking {
        thinking: "hmm".into(),
        signature: Some("sig".into()),
        redacted: false,
    };
    let history = vec![
        user("hi"),
        assistant(
            "openai",
            "openai-responses",
            vec![thinking.clone(), Content::Text { text: "a".into() }],
            StopReason::Stop,
        ),
        user("again"),
        assistant(
            "anthropic",
            "anthropic-messages",
            vec![thinking.clone(), Content::Text { text: "b".into() }],
            StopReason::Stop,
        ),
    ];
    let target = model("anthropic", "claude", "anthropic-messages", "");
    let out = transform_messages(&history, &target, &Compat::default());
    let Message::Assistant { content, .. } = &out[1] else {
        panic!()
    };
    assert_eq!(content, &vec![Content::Text { text: "a".into() }]);
    let Message::Assistant { content, .. } = &out[3] else {
        panic!()
    };
    assert_eq!(content[0], thinking);
}

#[test]
fn transform_normalizes_tool_ids_consistently() {
    let long = format!("call_abc|{}", "x".repeat(80));
    let history = vec![
        user("go"),
        assistant(
            "openai",
            "openai-responses",
            vec![call(&long), call("call_abc|y")],
            StopReason::ToolUse,
        ),
        tool_result(&long, "sunny"),
        tool_result("call_abc|y", "rainy"),
    ];
    let out = transform_messages(
        &history,
        &model("anthropic", "claude", "anthropic-messages", ""),
        &Compat::default(),
    );
    let Message::Assistant { content, .. } = &out[1] else {
        panic!()
    };
    let ids: Vec<&str> = content
        .iter()
        .map(|c| match c {
            Content::ToolCall { id, .. } => id.as_str(),
            _ => panic!(),
        })
        .collect();
    for id in &ids {
        assert!(
            id.len() <= 64
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{id}"
        );
    }
    assert_ne!(ids[0], ids[1]);
    let result_ids: Vec<&str> = out[2..]
        .iter()
        .map(|m| match m {
            Message::ToolResult { tool_call_id, .. } => tool_call_id.as_str(),
            _ => panic!(),
        })
        .collect();
    assert_eq!(result_ids, ids);

    // Chat Completions targets cap ids at 40.
    let out = transform_messages(
        &history,
        &model("openai", "gpt", "openai-completions", ""),
        &Compat::default(),
    );
    let Message::Assistant { content, .. } = &out[1] else {
        panic!()
    };
    assert!(
        content
            .iter()
            .all(|c| matches!(c, Content::ToolCall { id, .. } if id.len() <= 40))
    );
}

#[test]
fn transform_synthesizes_orphan_results_and_drops_empty() {
    let history = vec![
        user("go"),
        assistant(
            "openai",
            "openai-completions",
            vec![call("a"), call("b")],
            StopReason::ToolUse,
        ),
        tool_result("a", "ok"),
        tool_result("zzz", "no call"),
        user("stop"),
        assistant(
            "openai",
            "openai-completions",
            vec![Content::Text {
                text: String::new(),
            }],
            StopReason::Aborted,
        ),
        assistant(
            "openai",
            "openai-completions",
            vec![call("c")],
            StopReason::ToolUse,
        ),
    ];
    let out = transform_messages(
        &history,
        &model("openai", "gpt", "openai-completions", ""),
        &Compat::default(),
    );
    let summary: Vec<String> = out
        .iter()
        .map(|m| match m {
            Message::User { .. } => "user".into(),
            Message::Assistant { .. } => "assistant".into(),
            Message::ToolResult {
                tool_call_id,
                is_error,
                ..
            } => format!("result:{tool_call_id}:{is_error}"),
        })
        .collect();
    assert_eq!(
        summary,
        [
            "user",
            "assistant",
            "result:a:false",
            "result:b:true",
            "user",
            "assistant",
            "result:c:true"
        ]
    );
}

#[test]
fn cost_uses_per_million_rates_and_1h_write_premium() {
    let m = model("anthropic", "claude", "anthropic-messages", "");
    let usage = Usage {
        input: 1_000_000,
        output: 2_000_000,
        cache_read: 1_000_000,
        cache_write: 1_000_000,
        cost: Cost::default(),
    };
    let c = cost(&m, &usage, 0);
    approx(c.input.unwrap(), 3.0);
    approx(c.output.unwrap(), 30.0);
    approx(c.cache_read.unwrap(), 0.3);
    approx(c.cache_write.unwrap(), 3.75);
    approx(c.total.unwrap(), 37.05);
    // Half the writes are 1h: billed at 2x input instead of the 5m write rate.
    let c = cost(&m, &usage, 500_000);
    approx(c.cache_write.unwrap(), 3.75 / 2.0 + 3.0);
}

#[test]
fn rate_limit_headers_normalize() {
    let h: BTreeMap<String, String> = [
        // OpenAI / Groq / xAI
        ("x-ratelimit-limit-requests", "500"),
        ("x-ratelimit-remaining-requests", "9"),
        ("x-ratelimit-reset-requests", "1h2m3.5s"),
        ("x-ratelimit-reset-tokens", "20ms"),
        // Anthropic
        ("anthropic-ratelimit-input-tokens-remaining", "100"),
        (
            "anthropic-ratelimit-output-tokens-reset",
            "2024-02-29T23:59:59-05:30",
        ),
        ("anthropic-ratelimit-unified-5h-utilization", "0.1"),
        ("anthropic-ratelimit-tokens-limit", "not-a-number"),
        ("retry-after", "2"),
        ("content-type", "json"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let now = 1_000_000;
    let out = rate_limit_headers(&h, now);
    let expected: BTreeMap<String, String> = [
        ("requests-limit", "500".to_string()),
        ("requests-remaining", "9".into()),
        ("requests-reset", (now + 3_723_500).to_string()),
        ("tokens-reset", (now + 20).to_string()),
        ("input-tokens-remaining", "100".into()),
        ("output-tokens-reset", "1709270999000".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(out, expected);
    assert_eq!(retry_after(&h), Some(std::time::Duration::from_secs(2)));

    // OpenRouter: bare `x-ratelimit-<field>` for requests, reset in epoch ms; IETF draft reset in seconds.
    let h: BTreeMap<String, String> = [
        ("x-ratelimit-limit", "20"),
        ("x-ratelimit-reset", "1795608030000"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let out = rate_limit_headers(&h, now);
    assert_eq!(out["requests-limit"], "20");
    assert_eq!(out["requests-reset"], "1795608030000");
    let h = BTreeMap::from([("ratelimit-reset".to_string(), "30".to_string())]);
    assert_eq!(
        rate_limit_headers(&h, now)["requests-reset"],
        (now + 30_000).to_string()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn anthropic_rate_limit_headers_on_success() {
    let body = named_sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5", "content": [], "stop_reason": null, "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hi"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}}),
        json!({"type": "message_stop"}),
    ]);
    let headers = vec![
        ("anthropic-ratelimit-requests-limit", "50"),
        ("anthropic-ratelimit-requests-remaining", "49"),
        ("anthropic-ratelimit-requests-reset", "2026-11-25T12:00:30Z"),
        ("anthropic-ratelimit-input-tokens-limit", "30000"),
        ("anthropic-ratelimit-input-tokens-remaining", "29000"),
        (
            "anthropic-ratelimit-output-tokens-reset",
            "2026-11-25T12:00:00.500+09:00",
        ),
        ("anthropic-ratelimit-unified-status", "allowed"),
    ];
    let (base, _) = serve(vec![(200, headers, body)]).await;
    let m = model(
        "anthropic",
        "claude-sonnet-4-5",
        "anthropic-messages",
        &base,
    );
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("sk-ant"),
    ))
    .await;
    let (content, _, stop, metrics) = done(&events);
    assert_eq!((text_of(&content).as_str(), stop), ("hi", StopReason::Stop));
    assert_eq!(metrics.http_status, Some(200));
    let expected: BTreeMap<String, String> = [
        ("requests-limit", "50"),
        ("requests-remaining", "49"),
        ("requests-reset", "1795608030000"),
        ("input-tokens-limit", "30000"),
        ("input-tokens-remaining", "29000"),
        ("output-tokens-reset", "1795575600500"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    assert_eq!(metrics.rate_limit, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_rate_limit_headers_on_success() {
    let body = sse(&[
        json!({"id": "c", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "stop"}]}),
    ]) + "data: [DONE]\n\n";
    let headers = vec![
        ("x-ratelimit-limit-requests", "500"),
        ("x-ratelimit-remaining-requests", "499"),
        ("x-ratelimit-reset-requests", "120ms"),
        ("x-ratelimit-limit-tokens", "30000"),
        ("x-ratelimit-remaining-tokens", "29000"),
        ("x-ratelimit-reset-tokens", "6m0s"),
    ];
    let (base, _) = serve(vec![(200, headers, body)]).await;
    let m = model(
        "openai",
        "gpt-4.1",
        "openai-completions",
        &format!("{base}/v1"),
    );
    let before = now_ms();
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("k"),
    ))
    .await;
    let after = now_ms();
    let (content, _, _, metrics) = done(&events);
    assert_eq!(text_of(&content), "hi");
    assert_eq!(metrics.http_status, Some(200));
    let rl = &metrics.rate_limit;
    let keys: Vec<&str> = rl.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "requests-limit",
            "requests-remaining",
            "requests-reset",
            "tokens-limit",
            "tokens-remaining",
            "tokens-reset"
        ]
    );
    assert_eq!(
        (
            rl["requests-limit"].as_str(),
            rl["requests-remaining"].as_str()
        ),
        ("500", "499")
    );
    assert_eq!(
        (rl["tokens-limit"].as_str(), rl["tokens-remaining"].as_str()),
        ("30000", "29000")
    );
    let reset = |k: &str| rl[k].parse::<i64>().unwrap();
    assert!((before + 120..=after + 120).contains(&reset("requests-reset")));
    assert!((before + 360_000..=after + 360_000).contains(&reset("tokens-reset")));
}

fn anthropic_sse() -> String {
    named_sse(&[
        json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5", "content": [], "stop_reason": null,
            "usage": {"input_tokens": 10, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 1000, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Need the tool."}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-1"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Checking "}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "the weather."}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_01", "name": "get_weather", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"city\":"}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "\"Paris\"}"}}),
        json!({"type": "content_block_stop", "index": 2}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
        json!({"type": "message_stop"}),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn anthropic_messages_text_and_tool_call() {
    let body = anthropic_sse();
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let mut m = model(
        "anthropic",
        "claude-sonnet-4-5",
        "anthropic-messages",
        &base,
    );
    m.reasoning = true;
    let opts = StreamOptions {
        message_cache: Some(CacheTtl::Short),
        ..Default::default()
    };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("sk-ant"))).await;

    let (content, usage, stop, metrics) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(
        content[0],
        Content::Thinking {
            thinking: "Need the tool.".into(),
            signature: Some("sig-1".into()),
            redacted: false
        }
    );
    assert_eq!(text_of(&content), "Checking the weather.");
    assert_eq!(
        tool_end(&events),
        (
            "toolu_01".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    assert_eq!(content[2], call("toolu_01"));
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (10, 42, 1000, 100)
    );
    approx(
        usage.cost.total.unwrap(),
        (10.0 * 3.0 + 42.0 * 15.0 + 1000.0 * 0.3 + 100.0 * 3.75) / 1e6,
    );
    assert_eq!(metrics.http_status, Some(200));
    assert_eq!(metrics.retries, 0);
    assert!(metrics.ttft_ms.is_some());

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1/messages");
    assert_eq!(req.headers["x-api-key"], "sk-ant");
    assert_eq!(req.headers["anthropic-version"], "2023-06-01");
    assert_eq!(
        req.body["system"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
    let last_msg = req.body["messages"].as_array().unwrap().last().unwrap();
    let last_block = last_msg["content"].as_array().unwrap().last().unwrap();
    assert_eq!(last_block["cache_control"]["type"], "ephemeral");
    assert_eq!(req.body["tools"][0]["name"], "get_weather");
    assert_eq!(req.body["max_tokens"], 32_000);
}

#[tokio::test]
async fn anthropic_tail_reminder_follows_the_cache_breakpoint() {
    let (base, seen) = serve(vec![(200, vec![], anthropic_sse())]).await;
    let m = model(
        "anthropic",
        "claude-sonnet-4-5",
        "anthropic-messages",
        &base,
    );
    let opts = StreamOptions {
        message_cache: Some(CacheTtl::Short),
        tail_reminder: Some("Keep to SOUL.md.".into()),
        ..Default::default()
    };
    collect(run_stream(&m, &weather_ctx(), &opts, key("sk-ant"))).await;

    let req = &seen.lock().unwrap()[0];
    let messages = req.body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    let anchored = messages[0]["content"].as_array().unwrap().last().unwrap();
    assert_eq!(anchored["text"], "Weather in Paris?");
    assert_eq!(anchored["cache_control"]["type"], "ephemeral");
    let reminder = messages[1]["content"].as_array().unwrap().last().unwrap();
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(reminder["text"], "Keep to SOUL.md.");
    assert!(reminder.get("cache_control").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_completions_text_and_tool_call() {
    let chunk = |delta: Value, finish: Value| json!({"id": "c1", "object": "chat.completion.chunk", "model": "gpt-4.1", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    let mut body = sse(&[
        chunk(
            json!({"role": "assistant", "content": "Checking"}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}),
            Value::Null,
        ),
        chunk(json!({}), json!("tool_calls")),
        json!({"id": "c1", "object": "chat.completion.chunk", "model": "gpt-4.1", "choices": [],
            "usage": {"prompt_tokens": 120, "completion_tokens": 30, "total_tokens": 150, "prompt_tokens_details": {"cached_tokens": 100}}}),
    ]);
    body.push_str("data: [DONE]\n\n");
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model(
        "openai",
        "gpt-4.1",
        "openai-completions",
        &format!("{base}/v1"),
    );
    let opts = StreamOptions {
        session_id: Some("sess-1".into()),
        ..Default::default()
    };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("sk-oa"))).await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(
        tool_end(&events),
        (
            "call_1".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    let deltas: String = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCallDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "{\"city\":\"Paris\"}");
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (20, 30, 100, 0)
    );
    approx(
        usage.cost.total.unwrap(),
        (20.0 * 3.0 + 30.0 * 15.0 + 100.0 * 0.3) / 1e6,
    );

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1/chat/completions");
    assert_eq!(req.headers["authorization"], "Bearer sk-oa");
    assert_eq!(req.body["model"], "gpt-4.1");
    assert_eq!(req.body["prompt_cache_key"], "sess-1");
    assert_eq!(
        req.body["messages"][0],
        json!({"role": "system", "content": "You are helpful."})
    );
    assert_eq!(req.body["tools"][0]["function"]["name"], "get_weather");
}

fn responses_sse() -> String {
    sse(&[
        json!({"type": "response.created", "response": {"id": "resp1", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "item_id": "msg_1", "delta": "Checking"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text", "text": "Checking"}]}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_weather", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 1, "item_id": "fc_1", "delta": "{\"city\":\"Paris\"}"}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}),
        json!({"type": "response.completed", "response": {"id": "resp1", "status": "completed", "model": "gpt-5",
            "usage": {"input_tokens": 200, "input_tokens_details": {"cached_tokens": 150}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 220}}}),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_responses_text_and_tool_call() {
    let body = responses_sse();
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model("openai", "gpt-5", "openai-responses", &format!("{base}/v1"));
    let opts = StreamOptions {
        session_id: Some("sess-2".into()),
        ..Default::default()
    };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("sk-resp"))).await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(
        tool_end(&events),
        (
            "call_1".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    assert_eq!((usage.input, usage.output, usage.cache_read), (50, 20, 150));
    approx(
        usage.cost.total.unwrap(),
        (50.0 * 3.0 + 20.0 * 15.0 + 150.0 * 0.3) / 1e6,
    );

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1/responses");
    assert_eq!(req.headers["authorization"], "Bearer sk-resp");
    assert_eq!(req.body["instructions"], "You are helpful.");
    assert_eq!(req.body["store"], false);
    assert_eq!(req.body["prompt_cache_key"], "sess-2");
}

fn gemini_sse() -> String {
    sse(&[
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "Checking"}]}}],
            "usageMetadata": {"promptTokenCount": 300, "candidatesTokenCount": 5, "totalTokenCount": 305}}),
        json!({"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}, "thoughtSignature": "gsig"}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 300, "candidatesTokenCount": 25, "totalTokenCount": 325, "cachedContentTokenCount": 100}}),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn google_generative_ai_text_and_tool_call() {
    let body = gemini_sse();
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model(
        "google",
        "gemini-2.5-flash",
        "google-generative-ai",
        &format!("{base}/v1beta"),
    );
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("g-key"),
    ))
    .await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    let (_, name, args) = tool_end(&events);
    assert_eq!(
        (name.as_str(), args),
        ("get_weather", json!({"city": "Paris"}))
    );
    assert!(has_signature(&content, "gsig"), "{content:?}");
    assert_eq!(
        (usage.input, usage.output, usage.cache_read),
        (200, 25, 100)
    );
    approx(
        usage.cost.total.unwrap(),
        (200.0 * 3.0 + 25.0 * 15.0 + 100.0 * 0.3) / 1e6,
    );

    let req = &seen.lock().unwrap()[0];
    assert_eq!(
        req.path,
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
    );
    assert_eq!(req.headers["x-goog-api-key"], "g-key");
    assert!(!req.headers.contains_key("authorization"));
    assert_eq!(
        req.body["tools"][0]["functionDeclarations"][0]["name"],
        "get_weather"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_429_honoring_retry_after_then_succeeds() {
    let ok = sse(&[
        json!({"id": "c", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "stop"}]}),
    ]) + "data: [DONE]\n\n";
    let (base, seen) = serve(vec![
        (
            429,
            vec![
                ("retry-after", "0"),
                ("x-ratelimit-remaining-requests", "0"),
            ],
            r#"{"error":"slow down"}"#.into(),
        ),
        (200, vec![], ok),
    ])
    .await;
    let m = model(
        "openai",
        "gpt-4.1",
        "openai-completions",
        &format!("{base}/v1"),
    );
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("k"),
    ))
    .await;
    let (content, _, stop, metrics) = done(&events);
    assert_eq!(text_of(&content), "hi");
    assert_eq!(stop, StopReason::Stop);
    assert_eq!(metrics.retries, 1);
    assert_eq!(metrics.rate_limit["requests-remaining"], "0");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn non_retryable_error_is_terminal() {
    let (base, _) = serve(vec![(400, vec![], r#"{"error":"bad request"}"#.into())]).await;
    let m = model(
        "openai",
        "gpt-4.1",
        "openai-completions",
        &format!("{base}/v1"),
    );
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("k"),
    ))
    .await;
    let Some(Event::Error {
        message: Message::Assistant {
            stop_reason, error, ..
        },
        metrics,
    }) = events.last()
    else {
        panic!("{events:?}")
    };
    assert_eq!(*stop_reason, StopReason::Error);
    assert!(error.as_deref().unwrap().contains("bad request"));
    assert_eq!(metrics.http_status, Some(400));
    assert_eq!(metrics.retries, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_and_unknown_api() {
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let m = model(
        "openai",
        "gpt-4.1",
        "openai-completions",
        "http://127.0.0.1:9/v1",
    );
    let opts = StreamOptions {
        cancel: Some(token),
        ..Default::default()
    };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("k"))).await;
    assert!(matches!(
        events.last(),
        Some(Event::Error {
            message: Message::Assistant {
                stop_reason: StopReason::Aborted,
                ..
            },
            ..
        })
    ));

    let m = model("cursor", "x", "cursor-agent", "https://api2.cursor.sh");
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("k"),
    ))
    .await;
    let Some(Event::Error {
        message: Message::Assistant { error: Some(e), .. },
        ..
    }) = events.last()
    else {
        panic!()
    };
    assert!(e.contains("cursor-agent"), "{e}");
}

#[test]
fn claude_oauth_shaping_prefixes_system_and_tools() {
    let mut ctx = weather_ctx();
    ctx.messages.push(assistant(
        "anthropic",
        "anthropic-messages",
        vec![call("t1")],
        StopReason::ToolUse,
    ));
    ctx.messages.push(tool_result("t1", "sunny"));
    let auth = ResolvedAuth {
        system_prefix: Some("You are Claude Code.".into()),
        tool_prefix: Some("_".into()),
        ..Default::default()
    };
    let shaped = shape_context(ctx, &auth);
    assert_eq!(shaped.system[0].text, "You are Claude Code.");
    assert_eq!(shaped.system[1].text, "You are helpful.");
    assert_eq!(shaped.tools[0].name, "_get_weather");
    assert!(
        matches!(&shaped.messages[1], Message::Assistant { content, .. } if matches!(&content[0], Content::ToolCall { name, .. } if name == "_get_weather"))
    );
    assert!(
        matches!(&shaped.messages[2], Message::ToolResult { tool_name, .. } if tool_name == "_get_weather")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_oauth_tool_prefix_round_trip() {
    let body = named_sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 5, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_9", "name": "_get_weather", "input": {}}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Paris\"}"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ]);
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model(
        "anthropic",
        "claude-sonnet-4-5",
        "anthropic-messages",
        &base,
    );
    let auth = ResolvedAuth {
        system_prefix: Some("You are Claude Code.".into()),
        tool_prefix: Some("_".into()),
        ..bearer("oat")
    };
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        auth,
    ))
    .await;
    let (content, _, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content[0], call("toolu_9"));
    assert_eq!(tool_end(&events).1, "get_weather");
    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.body["tools"][0]["name"], "_get_weather");
    assert_eq!(req.body["system"][0]["text"], "You are Claude Code.");
    assert_eq!(req.headers["authorization"], "Bearer oat");
}

fn bearer(t: &str) -> ResolvedAuth {
    ResolvedAuth {
        bearer: Some(t.into()),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn vertex_anthropic_raw_predict() {
    let (base, seen) = serve(vec![(200, vec![], anthropic_sse())]).await;
    let path = "/v1/projects/p1/locations/us-east5/publishers/anthropic/models/claude-sonnet-4-5@20250929:streamRawPredict";
    let mut m = model(
        "google-vertex",
        "claude-sonnet-4-5@20250929",
        "anthropic-messages",
        &format!("{base}{path}"),
    );
    m.reasoning = true;
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        bearer("ya29.tok"),
    ))
    .await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking the weather.");
    assert_eq!(
        tool_end(&events),
        (
            "toolu_01".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (10, 42, 1000, 100)
    );

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, path);
    assert_eq!(req.headers["authorization"], "Bearer ya29.tok");
    assert!(!req.headers.contains_key("x-api-key"));
    assert!(!req.headers.contains_key("anthropic-version"));
    assert_eq!(req.body["anthropic_version"], "vertex-2023-10-16");
    assert!(req.body.get("model").is_none(), "{}", req.body);
    assert_eq!(
        req.body["system"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
    assert_eq!(req.body["tools"][0]["name"], "get_weather");
}

#[tokio::test(flavor = "multi_thread")]
async fn vertex_gemini_with_oauth() {
    let (base, seen) = serve(vec![(200, vec![], gemini_sse())]).await;
    let m = model(
        "google-vertex",
        "gemini-2.5-pro",
        "google-vertex",
        "https://{location}-aiplatform.googleapis.com",
    );
    let auth = ResolvedAuth {
        base_url: Some(format!("{base}/v1/projects/p1/locations/us-central1")),
        ..bearer("ya29.v")
    };
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        auth,
    ))
    .await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    let (_, name, args) = tool_end(&events);
    assert_eq!(
        (name.as_str(), args),
        ("get_weather", json!({"city": "Paris"}))
    );
    assert!(has_signature(&content, "gsig"));
    assert_eq!(
        (usage.input, usage.output, usage.cache_read),
        (200, 25, 100)
    );

    let req = &seen.lock().unwrap()[0];
    assert_eq!(
        req.path,
        "/v1/projects/p1/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(req.headers["authorization"], "Bearer ya29.v");
    assert!(!req.headers.contains_key("x-goog-api-key"));
    assert_eq!(
        req.body["systemInstruction"]["parts"][0]["text"],
        "You are helpful."
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_encrypted_reasoning_round_trip() {
    let item = json!({"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Think."}], "encrypted_content": "ENC"});
    let first = sse(&[
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "summary_index": 0, "delta": "Think."}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.output_text.delta", "output_index": 1, "content_index": 0, "delta": "Done."}),
        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 10, "output_tokens": 5}}}),
    ]);
    let second = sse(&[
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Again."}),
        json!({"type": "response.completed", "response": {"status": "completed", "usage": {"input_tokens": 20, "output_tokens": 2}}}),
    ]);
    let (base, seen) = serve(vec![(200, vec![], first), (200, vec![], second)]).await;
    let mut m = model(
        "openai-codex",
        "gpt-5",
        "openai-codex-responses",
        &format!("{base}/backend-api"),
    );
    m.reasoning = true;
    let opts = StreamOptions {
        reasoning: Some(Effort::Medium),
        temperature: Some(0.3),
        max_tokens: Some(1000),
        session_id: Some("sess".into()),
        ..Default::default()
    };
    let mut ctx = weather_ctx();
    let events = collect(run_stream(&m, &ctx, &opts, bearer("tok"))).await;
    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::Stop);
    let Content::Thinking {
        thinking,
        signature: Some(sig),
        ..
    } = &content[0]
    else {
        panic!("{content:?}")
    };
    assert_eq!(thinking, "Think.");
    assert_eq!(serde_json::from_str::<Value>(sig).unwrap(), item);
    assert_eq!(text_of(&content), "Done.");
    assert_eq!((usage.input, usage.output), (10, 5));

    let Some(Event::Done { message, .. }) = events.last() else {
        unreachable!()
    };
    ctx.messages.push(message.clone());
    ctx.messages.push(user("more"));
    let events = collect(run_stream(&m, &ctx, &opts, bearer("tok"))).await;
    assert_eq!(text_of(&done(&events).0), "Again.");

    let reqs = seen.lock().unwrap();
    let req = &reqs[0];
    assert_eq!(req.path, "/backend-api/codex/responses");
    assert_eq!(req.headers["authorization"], "Bearer tok");
    assert_eq!(req.body["store"], false);
    // codex-rs 0.162+: the system prompt is a leading developer message, not `instructions`, with the
    // id omp derives from the thread (`msg_<uuidv5(uuidv5(OID, "sess"), text)>`).
    assert!(req.body.get("instructions").is_none());
    assert_eq!(
        req.body["input"][0],
        json!({
            "id": "msg_489a910d-983e-511e-b3eb-99e76731e169",
            "type": "message",
            "role": "developer",
            "content": [{"type": "input_text", "text": "You are helpful."}],
            "internal_chat_message_metadata_passthrough": {"content_item_kinds": ["model.base_instructions"]},
        })
    );
    assert_eq!(req.headers["session-id"], "sess");
    assert!(
        !req.headers.contains_key("session_id") && !req.headers.contains_key("conversation_id")
    );
    assert_eq!(req.body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(req.body["reasoning"]["effort"], "medium");
    assert_eq!(req.body["prompt_cache_key"], "sess");
    // The Codex backend refuses output caps and sampling parameters.
    assert!(req.body.get("max_output_tokens").is_none());
    assert!(req.body.get("temperature").is_none());
    // The encrypted reasoning item goes back verbatim, before the assistant text.
    let input = reqs[1].body["input"].as_array().unwrap();
    assert_eq!(input[2], item);
    assert_eq!(input[3]["type"], "message");
    assert_eq!(input[3]["content"][0]["text"], "Done.");
}

#[tokio::test(flavor = "multi_thread")]
async fn azure_responses_api_key() {
    let (base, seen) = serve(vec![(200, vec![], responses_sse())]).await;
    let m = model(
        "azure",
        "gpt-5",
        "azure-openai-responses",
        &format!("{base}/openai/v1"),
    );
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("az-key"),
    ))
    .await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(
        tool_end(&events),
        (
            "call_1".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    assert_eq!((usage.input, usage.output, usage.cache_read), (50, 20, 150));

    let req = &seen.lock().unwrap()[0];
    assert!(
        req.path.starts_with("/openai/v1/responses?api-version="),
        "{}",
        req.path
    );
    assert_eq!(req.headers["api-key"], "az-key");
    assert!(!req.headers.contains_key("authorization"));
    assert_eq!(req.body["instructions"], "You are helpful.");
    assert_eq!(req.body["store"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn ollama_chat_ndjson() {
    let lines = [
        json!({"model": "qwen3", "message": {"role": "assistant", "content": "", "thinking": "Need weather."}, "done": false}),
        json!({"model": "qwen3", "message": {"role": "assistant", "content": "Checking"}, "done": false}),
        json!({"model": "qwen3", "message": {"role": "assistant", "content": "",
            "tool_calls": [{"id": "call_o1", "function": {"name": "get_weather", "arguments": {"city": "Paris"}}}]}, "done": false}),
        json!({"model": "qwen3", "message": {"role": "assistant", "content": ""}, "done": true, "done_reason": "stop",
            "prompt_eval_count": 50, "prompt_eval_cached_count": 20, "eval_count": 12}),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let mut m = model("ollama-cloud", "qwen3", "ollama-chat", &base);
    m.reasoning = true;
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("ol-key"),
    ))
    .await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(
        content[0],
        Content::Thinking {
            thinking: "Need weather.".into(),
            signature: None,
            redacted: false
        }
    );
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(
        tool_end(&events),
        (
            "call_o1".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    assert_eq!((usage.input, usage.output, usage.cache_read), (30, 12, 20));
    approx(
        usage.cost.total.unwrap(),
        (30.0 * 3.0 + 12.0 * 15.0 + 20.0 * 0.3) / 1e6,
    );

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/api/chat");
    assert_eq!(req.headers["authorization"], "Bearer ol-key");
    assert_eq!(req.body["model"], "qwen3");
    assert_eq!(req.body["stream"], true);
    assert_eq!(req.body["tools"][0]["function"]["name"], "get_weather");
}

#[tokio::test(flavor = "multi_thread")]
async fn openrouter_reasoning_details_round_trip() {
    let detail = json!({"type": "reasoning.text", "text": "Need weather.", "signature": "or-sig", "format": "anthropic-claude-v1", "index": 0});
    let chunk = |delta: Value, finish: Value| json!({"id": "gen-1", "object": "chat.completion.chunk", "model": "anthropic/claude-sonnet-4.5", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    let first = sse(&[
        chunk(
            json!({"role": "assistant", "content": "", "reasoning": "Need weather.", "reasoning_details": [detail]}),
            Value::Null,
        ),
        chunk(json!({"content": "Checking"}), Value::Null),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "toolu_or", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}]}),
            Value::Null,
        ),
        chunk(json!({}), json!("tool_calls")),
        json!({"id": "gen-1", "object": "chat.completion.chunk", "model": "anthropic/claude-sonnet-4.5", "choices": [],
            "usage": {"cost": 0.012, "prompt_tokens": 400, "completion_tokens": 40, "total_tokens": 440, "prompt_tokens_details": {"cached_tokens": 300, "cache_write_tokens": 50}}}),
    ]) + "data: [DONE]\n\n";
    let second = sse(&[chunk(
        json!({"role": "assistant", "content": "Sunny."}),
        json!("stop"),
    )]) + "data: [DONE]\n\n";
    let (base, seen) = serve(vec![(200, vec![], first), (200, vec![], second)]).await;
    let mut m = model(
        "openrouter",
        "anthropic/claude-sonnet-4.5",
        "openrouter",
        &format!("{base}/api/v1"),
    );
    m.reasoning = true;
    let opts = StreamOptions {
        session_id: Some("s".into()),
        reasoning: Some(Effort::Medium),
        ..Default::default()
    };
    let mut ctx = weather_ctx();
    let events = collect(run_stream(&m, &ctx, &opts, key("or-key"))).await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert!(
        matches!(&content[0], Content::Thinking { thinking, signature: None, .. } if thinking == "Need weather."),
        "{content:?}"
    );
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(
        tool_end(&events),
        (
            "toolu_or".into(),
            "get_weather".into(),
            json!({"city": "Paris"})
        )
    );
    let stored: Vec<Value> = content
        .iter()
        .filter_map(|c| match c {
            Content::Thinking {
                signature: Some(s), ..
            } => serde_json::from_str(s).ok(),
            _ => None,
        })
        .collect();
    assert_eq!(stored, vec![detail.clone()]);
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cache_read,
            usage.cache_write
        ),
        (50, 40, 300, 50)
    );
    assert_eq!(usage.cost.total, Some(0.012));
    assert_eq!(usage.cost.input, None);
    assert_eq!(usage.cost.output, None);

    // The next turn replays the details verbatim.
    let Some(Event::Done { message, .. }) = events.last() else {
        unreachable!()
    };
    ctx.messages.push(message.clone());
    ctx.messages.push(tool_result("toolu_or", "sunny"));
    let events = collect(run_stream(&m, &ctx, &opts, key("or-key"))).await;
    assert_eq!(text_of(&done(&events).0), "Sunny.");
    assert_eq!(done(&events).1.cost.total, None);

    let reqs = seen.lock().unwrap();
    assert_eq!(reqs[0].path, "/api/v1/chat/completions");
    assert_eq!(reqs[0].headers["authorization"], "Bearer or-key");
    assert_eq!(reqs[0].body["model"], "anthropic/claude-sonnet-4.5");
    assert_eq!(reqs[0].body["prompt_cache_key"], "s");
    let replayed = &reqs[1].body["messages"][2];
    assert_eq!(replayed["role"], "assistant", "{}", reqs[1].body);
    assert_eq!(replayed["reasoning_details"], json!([detail]));
    assert_eq!(replayed["tool_calls"][0]["id"], "toolu_or");
    assert_eq!(reqs[1].body["messages"][3]["tool_call_id"], "toolu_or");
}

fn mistral_compat() -> Compat {
    Compat {
        tool_result_name: true,
        mistral_tool_ids: true,
        assistant_after_tool_result: true,
        no_sampling: true,
        ..Default::default()
    }
}

fn roles(body: &Value) -> Vec<&str> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect()
}

#[test]
fn completions_compat_shapes_history() {
    let m = model(
        "mistral",
        "devstral",
        "openai-completions",
        "https://api.mistral.ai/v1",
    );
    let mut ctx = weather_ctx();
    ctx.system.push(SystemBlock {
        text: "Second.".into(),
        cache: None,
    });
    ctx.messages.extend([
        assistant(
            "openai",
            "openai-responses",
            vec![call("call_abc|fc_123456789")],
            StopReason::ToolUse,
        ),
        tool_result("call_abc|fc_123456789", "sunny"),
        user("thanks"),
    ]);
    let opts = StreamOptions {
        temperature: Some(0.5),
        ..Default::default()
    };
    let body = completions_body(&m, &mistral_compat(), &ctx, &opts);
    // One joined system message (no multi_system), a bridge between tool result and user.
    assert_eq!(
        roles(&body),
        ["system", "user", "assistant", "tool", "assistant", "user"]
    );
    let messages = &body["messages"];
    assert_eq!(messages[0]["content"], "You are helpful.\n\nSecond.");
    let id = messages[2]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(id.len(), 9);
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    assert_eq!(
        messages[3],
        json!({"role": "tool", "tool_call_id": id, "name": "get_weather", "content": "sunny"})
    );
    assert_eq!(
        messages[4],
        json!({"role": "assistant", "content": "I have processed the tool results."})
    );
    assert!(body.get("temperature").is_none());
    // Mistral-family hosts reject reasoning fields they did not ask for.
    assert!(messages[2].get("reasoning_content").is_none());

    // Without the flags: no tool name, no bridge, temperature sent, several system messages kept.
    let multi = Compat {
        multi_system: true,
        ..Default::default()
    };
    let body = completions_body(&m, &multi, &ctx, &opts);
    assert_eq!(
        roles(&body),
        ["system", "system", "user", "assistant", "tool", "user"]
    );
    assert!(body["messages"][4].get("name").is_none());
    assert_eq!(body["temperature"], json!(0.5));
}

#[test]
fn completions_compat_reasoning_content_placeholders() {
    let m = model(
        "deepseek",
        "deepseek-v4",
        "openai-completions",
        "https://api.deepseek.com/v1",
    );
    let mut ctx = weather_ctx();
    ctx.messages.extend([
        assistant(
            "openai",
            "openai-responses",
            vec![call("c1")],
            StopReason::ToolUse,
        ),
        tool_result("c1", "sunny"),
        assistant(
            "openai",
            "openai-responses",
            vec![Content::Text {
                text: "Sunny.".into(),
            }],
            StopReason::Stop,
        ),
        user("ok"),
    ]);
    let reasoning = |compat: &Compat| -> Vec<Option<String>> {
        let body = completions_body(&m, compat, &ctx, &StreamOptions::default());
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .map(|m| {
                m.get("reasoning_content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    };
    let strict_all = Compat {
        reasoning_for_tool_calls: true,
        reasoning_all_turns: true,
        ..Default::default()
    };
    assert_eq!(
        reasoning(&strict_all),
        [Some(String::new()), Some(String::new())]
    );
    let tool_turns_only = Compat {
        reasoning_for_tool_calls: true,
        synthetic_reasoning: true,
        ..Default::default()
    };
    assert_eq!(reasoning(&tool_turns_only), [Some(".".to_string()), None]);
    assert_eq!(reasoning(&Compat::default()), [None, None]);
}

#[test]
fn completions_reasoning_field_variants() {
    let m = model(
        "kimi",
        "k3",
        "openai-completions",
        "https://api.example.com/v1",
    );
    let thinking = Content::Thinking {
        thinking: "Need weather.".into(),
        signature: None,
        redacted: false,
    };
    let mut ctx = weather_ctx();
    ctx.messages.extend([
        assistant(
            "kimi",
            "openai-completions",
            vec![thinking, call("c1")],
            StopReason::ToolUse,
        ),
        tool_result("c1", "sunny"),
    ]);
    let body =
        |m: &Model, compat: &Compat| completions_body(m, compat, &ctx, &StreamOptions::default());

    // Own-origin thinking replays under the host's field name.
    let named = Compat {
        reasoning_for_tool_calls: true,
        reasoning_field: Some("reasoning".into()),
        ..Default::default()
    };
    let replayed = &body(&m, &named)["messages"][2];
    assert_eq!(replayed["reasoning"], "Need weather.");
    assert!(replayed.get("reasoning_content").is_none());
    let default_field = Compat {
        reasoning_for_tool_calls: true,
        ..Default::default()
    };
    assert_eq!(
        body(&m, &default_field)["messages"][2]["reasoning_content"],
        "Need weather."
    );
    // OpenRouter defaults to its own `reasoning` field (foreign thinking is dropped, so a placeholder).
    let mut or = m.clone();
    or.api = "openrouter".into();
    let b = body(&or, &default_field);
    assert_eq!(b["messages"][2]["reasoning"], "", "{b}");
    assert!(b["messages"][2].get("reasoning_content").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn completions_streams_each_reasoning_field() {
    for field in ["reasoning_content", "reasoning", "reasoning_text"] {
        let chunk = |delta: Value, finish: Value| json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
        let body = sse(&[
            chunk(json!({field: "Hmm."}), Value::Null),
            chunk(json!({"content": "Hi"}), json!("stop")),
        ]) + "data: [DONE]\n\n";
        let (base, _) = serve(vec![(200, vec![], body)]).await;
        let m = model("x", "m", "openai-completions", &format!("{base}/v1"));
        let events = collect(run_stream(
            &m,
            &weather_ctx(),
            &StreamOptions::default(),
            key("k"),
        ))
        .await;
        let (content, _, _, _) = done(&events);
        assert_eq!(
            content[0],
            Content::Thinking {
                thinking: "Hmm.".into(),
                signature: None,
                redacted: false
            },
            "{field}"
        );
        assert_eq!(text_of(&content), "Hi");
    }
}

#[test]
fn completions_strict_only_where_supported() {
    let m = model("x", "m", "openai-completions", "https://api.example.com/v1");
    let mut ctx = weather_ctx();
    let strict_of = |ctx: &Context, compat: &Compat| {
        completions_body(&m, compat, ctx, &StreamOptions::default())["tools"][0]["function"]
            .get("strict")
            .cloned()
    };
    // Non-strict hosts never see the field.
    assert_eq!(strict_of(&ctx, &Compat::default()), None);
    let strict = Compat {
        strict_tools: true,
        ..Default::default()
    };
    // `weather_ctx`'s schema is open (no `additionalProperties: false`), so strict mode cannot hold.
    assert_eq!(strict_of(&ctx, &strict), None);
    ctx.tools[0].parameters = json!({
        "type": "object",
        "properties": {"city": {"type": "string"}},
        "required": ["city"],
        "additionalProperties": false,
    });
    assert_eq!(strict_of(&ctx, &strict), Some(json!(true)));
    assert_eq!(strict_of(&ctx, &Compat::default()), None);
}

#[test]
fn images_are_replaced_for_text_only_models() {
    let m = model(
        "x",
        "text-only",
        "openai-completions",
        "http://localhost/v1",
    );
    let mut ctx = weather_ctx();
    ctx.messages = vec![Message::User {
        content: vec![
            Content::Text { text: "see".into() },
            Content::Image {
                mime_type: "image/png".into(),
                data: "AAAA".into(),
            },
        ],
        timestamp: 1,
    }];
    let body = completions_body(&m, &Compat::default(), &ctx, &StreamOptions::default());
    let parts = body["messages"][1]["content"].as_array().unwrap();
    assert!(parts.iter().all(|p| p["type"] == "text"), "{parts:?}");
}

// region: image generation

fn image_model(provider: &str, id: &str, api: &str, base_url: &str) -> Model {
    Model {
        kind: Some("image".into()),
        cost: ModelCost {
            input: 5.0,
            output: 30.0,
            ..Default::default()
        },
        ..model(provider, id, api, base_url)
    }
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfake";

fn b64(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn image_router(models: Vec<Model>, compat: std::collections::HashMap<String, Compat>) -> Router {
    Router::new(
        Arc::new(Catalog::with_compat(models, compat)),
        Arc::new(AuthStore::in_memory()),
    )
    .unwrap()
}

fn image_req(prompt: &str, size: Option<&str>, count: u32) -> ImageRequest {
    ImageRequest {
        prompt: prompt.into(),
        size: size.map(str::to_string),
        quality: Some("high".into()),
        count,
        cancel: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_images_api_request_and_decode() {
    let resp = json!({
        "data": [{"b64_json": b64(PNG)}],
        "usage": {"input_tokens": 100_000, "output_tokens": 200_000},
    });
    let (base, seen) = serve(vec![(200, vec![], resp.to_string())]).await;
    let m = image_model("openai", "gpt-image-2.5-flare", "openai-images", &base);
    let router = image_router(vec![m.clone()], Default::default());
    let out = router
        .generate_image(&m, &image_req("a fox", Some("16:9"), 1))
        .await
        .unwrap();
    assert_eq!(out.images.len(), 1);
    assert_eq!(out.images[0].mime_type, "image/png");
    assert_eq!(out.images[0].data, PNG);
    assert_eq!(out.usage.cost.total, None);
    let rec = &seen.lock().unwrap()[0];
    assert_eq!(rec.path, "/images/generations");
    assert_eq!(rec.body["model"], "gpt-image-2.5-flare");
    assert_eq!(rec.body["size"], "1536x1024");
    assert_eq!(rec.body["quality"], "high");
    assert_eq!(rec.body["n"], 1);
    // GPT image models always return base64 and reject `response_format`.
    assert!(rec.body.get("response_format").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn gemini_image_request_and_decode() {
    let resp = json!({
        "candidates": [{"content": {"parts": [
            {"text": "here"},
            {"inlineData": {"mimeType": "image/png", "data": b64(PNG)}},
        ]}}],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 1290},
    });
    let (base, seen) = serve(vec![(200, vec![], resp.to_string())]).await;
    let m = image_model(
        "google",
        "gemini-3.1-flash-image",
        "google-generative-ai",
        &base,
    );
    let router = image_router(vec![m.clone()], Default::default());
    let out = router
        .generate_image(&m, &image_req("a fox", Some("1536x864"), 1))
        .await
        .unwrap();
    assert_eq!(out.images[0].data, PNG);
    assert_eq!(out.text.as_deref(), Some("here"));
    assert_eq!(out.usage.output, 1290);
    let rec = &seen.lock().unwrap()[0];
    assert_eq!(rec.path, "/models/gemini-3.1-flash-image:generateContent");
    assert_eq!(
        rec.body["generationConfig"]["responseModalities"],
        json!(["IMAGE"])
    );
    assert_eq!(
        rec.body["generationConfig"]["imageConfig"]["aspectRatio"],
        "16:9"
    );
    assert_eq!(rec.body["contents"][0]["parts"][0]["text"], "a fox");
}

#[tokio::test(flavor = "multi_thread")]
async fn hosted_image_tool_uses_the_cheapest_carrier() {
    let events = sse(&[
        json!({"type": "response.output_item.done", "item": {"type": "image_generation_call", "result": b64(PNG)}}),
        json!({"type": "response.completed", "response": {
            "output": [],
            "tools": [{"type": "image_generation", "model": "gpt-image-2"}],
            "usage": {"input_tokens": 50, "output_tokens": 10},
        }}),
    ]);
    let (base, seen) = serve(vec![(200, vec![], events)]).await;
    let img = image_model("openai", "gpt-image-2", "openai-responses", &base);
    let cheap = model("openai", "gpt-cheap", "openai-responses", &base);
    let dear = Model {
        cost: ModelCost {
            input: 30.0,
            ..Default::default()
        },
        ..model("openai", "gpt-dear", "openai-responses", &base)
    };
    let carrier = Compat {
        hosted_image: true,
        ..Default::default()
    };
    let compat = [
        (model_ref(&cheap), carrier.clone()),
        (model_ref(&dear), carrier),
    ]
    .into_iter()
    .collect();
    let router = image_router(vec![img.clone(), dear, cheap], compat);
    let out = router
        .generate_image(&img, &image_req("a fox", Some("1024x1024"), 1))
        .await
        .unwrap();
    assert_eq!(out.images[0].data, PNG);
    assert_eq!(out.model.as_deref(), Some("gpt-image-2"));
    let rec = &seen.lock().unwrap()[0];
    assert_eq!(rec.path, "/responses");
    assert_eq!(rec.body["model"], "gpt-cheap");
    assert_eq!(rec.body["tools"][0]["type"], "image_generation");
    assert_eq!(rec.body["tools"][0]["model"], "gpt-image-2");
    assert_eq!(rec.body["tools"][0]["size"], "1024x1024");
    assert_eq!(rec.body["tool_choice"]["type"], "image_generation");
}

#[tokio::test]
async fn chat_models_cannot_generate_images() {
    let m = model(
        "openai",
        "gpt-5",
        "openai-responses",
        "http://localhost:1/v1",
    );
    let router = image_router(vec![m.clone()], Default::default());
    let err = router
        .generate_image(&m, &image_req("a fox", None, 1))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not an image model"), "{err}");
}

#[tokio::test]
async fn agy_image_models_go_to_the_antigravity_cli() {
    let m = image_model(
        "antigravity-cli",
        "gemini-nano-banana-3",
        "antigravity-acp",
        "https://antigravity.google",
    );
    let router = image_router(vec![m.clone()], Default::default());
    let err = router
        .generate_image(&m, &image_req("a fox", None, 1))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Antigravity CLI requires sign-in in Settings"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn subscription_windows_from_response_headers() {
    let body = sse(&[
        json!({"type": "response.output_text.delta", "item_id": "m", "output_index": 0, "content_index": 0, "delta": "hi"}),
        json!({"type": "response.completed", "response": {"id": "r", "status": "completed", "usage": {"input_tokens": 1, "output_tokens": 1}}}),
    ]);
    let headers = vec![
        ("x-codex-primary-used-percent", "12"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "1795634541"),
        ("x-codex-secondary-used-percent", "7"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-at", "1795864486"),
    ];
    let (base, _) = serve(vec![(200, headers, body)]).await;
    let m = model("openai", "gpt-5", "openai-responses", &format!("{base}/v1"));
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("k"),
    ))
    .await;
    let (_, _, _, metrics) = done(&events);
    let got: Vec<(&str, &str, f64)> = metrics
        .quota
        .iter()
        .map(|w| (w.provider.as_str(), w.window.as_str(), w.used_fraction))
        .collect();
    assert_eq!(
        got,
        [
            ("openai-codex", "5h", 0.12),
            ("openai-codex", "weekly", 0.07)
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_limit_429_is_terminal_and_names_the_window() {
    let (base, seen) = serve(vec![(
        429,
        vec![
            ("anthropic-ratelimit-unified-status", "rejected"),
            ("anthropic-ratelimit-unified-representative-claim", "five_hour"),
            ("anthropic-ratelimit-unified-reset", "1795640400"),
            ("anthropic-ratelimit-unified-5h-utilization", "1.0"),
            ("anthropic-ratelimit-unified-5h-reset", "1795640400"),
            ("anthropic-ratelimit-unified-5h-status", "rejected"),
            ("retry-after", "0"),
        ],
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your account's rate limit. Please try again later."}}"#.into(),
    )])
    .await;
    let m = model(
        "anthropic",
        "claude-sonnet-4-5",
        "anthropic-messages",
        &base,
    );
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("sk-ant"),
    ))
    .await;
    let Some(Event::Error {
        message: Message::Assistant { error, .. },
        metrics,
    }) = events.last()
    else {
        panic!("{events:?}")
    };
    let error = error.as_deref().unwrap();
    assert!(
        error.starts_with(
            "HTTP 429: usage limit reached (anthropic 5h, resets 2026-11-25T21:00:00Z)"
        ),
        "{error}"
    );
    assert_eq!(metrics.retries, 0, "a usage limit is not retried");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(metrics.quota[0].limited);
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_usage_limit_body_without_headers() {
    let (base, _) = serve(vec![(
        429,
        vec![],
        r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"plus","resets_at":1795864486}}"#.into(),
    )])
    .await;
    let m = model("openai", "gpt-5", "openai-responses", &format!("{base}/v1"));
    let events = collect(run_stream(
        &m,
        &weather_ctx(),
        &StreamOptions::default(),
        key("k"),
    ))
    .await;
    let Some(Event::Error { metrics, .. }) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(metrics.retries, 0);
    assert_eq!(metrics.quota[0].window, "usage-limit");
    assert!(metrics.quota[0].limited);
}
