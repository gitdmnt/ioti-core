use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use genai::adapter::AdapterKind;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::convert::{adapter_kind, transform_messages};
use super::*;
use crate::{CacheTtl, Message, ModelCost, ToolDef};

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
        cost: ModelCost { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 },
        context_window: 200_000,
        max_tokens: 64_000,
        headers: BTreeMap::new(),
    }
}

fn user(text: &str) -> Message {
    Message::User { content: vec![Content::Text { text: text.into() }], timestamp: 1 }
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
    Content::ToolCall { id: id.into(), name: "get_weather".into(), arguments: json!({"city": "Paris"}) }
}

fn weather_ctx() -> Context {
    Context {
        system: vec![SystemBlock { text: "You are helpful.".into(), cache: Some(CacheTtl::Long) }],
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
            let len: usize = req_headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
            while buf.len() < header_end + len {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
            }
            let req_body = serde_json::from_slice(&buf[header_end..header_end + len]).unwrap_or(Value::Null);
            log.lock().unwrap().push(Recorded { path, headers: req_headers, body: req_body });

            let mut resp = format!("HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
            let content_type = if status == 200 { "text/event-stream" } else { "application/json" };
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
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect()
}

fn run_stream(model: &Model, ctx: &Context, opts: &StreamOptions, auth: ResolvedAuth) -> EventStream {
    let client = Client::builder().build().unwrap();
    let compat = Compat::default();
    drive(produce(client, model.clone(), compat, ctx.clone(), opts.clone(), async move { Ok(auth) }))
}

async fn collect(stream: EventStream) -> Vec<Event> {
    stream.collect().await
}

fn key(k: &str) -> ResolvedAuth {
    ResolvedAuth { api_key: Some(k.into()), ..Default::default() }
}

/// Final message of a successful stream plus checks shared by all providers.
fn done(events: &[Event]) -> (Vec<Content>, Usage, StopReason, RequestMetrics) {
    assert!(matches!(events.first(), Some(Event::Start)), "{events:?}");
    let Some(Event::Done { message: Message::Assistant { content, usage, stop_reason, .. }, metrics }) = events.last() else {
        panic!("no Done: {events:?}")
    };
    // Every delta index points at the content block of the matching kind.
    for ev in events {
        match ev {
            Event::TextDelta { index, .. } => assert!(matches!(content[*index], Content::Text { .. })),
            Event::ThinkingDelta { index, .. } => assert!(matches!(content[*index], Content::Thinking { .. })),
            Event::ToolCallStart { index, .. } | Event::ToolCallDelta { index, .. } | Event::ToolCallEnd { index, .. } => {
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
            Event::ToolCallEnd { id, name, arguments, .. } => Some((id.clone(), name.clone(), arguments.clone())),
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
    assert_eq!(adapter_kind("openai-completions"), Some(AdapterKind::OpenAI));
    assert_eq!(adapter_kind("openrouter"), Some(AdapterKind::OpenRouter));
    assert_eq!(adapter_kind("anthropic-messages"), Some(AdapterKind::Anthropic));
    assert_eq!(adapter_kind("openai-responses"), Some(AdapterKind::OpenAIResp));
    assert_eq!(adapter_kind("azure-openai-responses"), Some(AdapterKind::OpenAIResp));
    assert_eq!(adapter_kind("openai-codex-responses"), Some(AdapterKind::OpenAIResp));
    assert_eq!(adapter_kind("bedrock-converse-stream"), Some(AdapterKind::BedrockSigv4));
    assert_eq!(adapter_kind("google-generative-ai"), Some(AdapterKind::Gemini));
    assert_eq!(adapter_kind("google-vertex"), Some(AdapterKind::Vertex));
    assert_eq!(adapter_kind("ollama-chat"), Some(AdapterKind::OllamaCloud));
    assert_eq!(adapter_kind("google-gemini-cli"), None);
    assert_eq!(adapter_kind("cursor-agent"), None);
}

#[test]
fn targets_endpoint_and_auth() {
    let url_headers = |m: &Model, auth: &ResolvedAuth| match convert::target(m, &Compat::default(), auth).unwrap().service.auth {
        genai::resolver::AuthData::RequestOverride { url, headers } => {
            (url, headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<BTreeMap<_, _>>())
        }
        _ => panic!("expected override"),
    };
    let codex = model("openai-codex", "gpt-5", "openai-codex-responses", "https://chatgpt.com/backend-api");
    let (url, h) = url_headers(&codex, &ResolvedAuth { bearer: Some("tok".into()), ..Default::default() });
    assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");
    assert_eq!(h["authorization"], "Bearer tok");
    let auth = ResolvedAuth { bearer: Some("t".into()), base_url: Some("https://chatgpt.com/backend-api/codex".into()), ..Default::default() };
    assert_eq!(url_headers(&codex, &auth).0, "https://chatgpt.com/backend-api/codex/responses");

    let mut claude = model("anthropic", "claude", "anthropic-messages", "https://api.anthropic.com");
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

    let azure = model("azure", "gpt-5", "azure-openai-responses", "https://r.openai.azure.com/openai/v1/");
    let (url, h) = url_headers(&azure, &key("az"));
    assert!(url.starts_with("https://r.openai.azure.com/openai/v1/responses?api-version="), "{url}");
    assert_eq!(h["api-key"], "az");

    let mut routed = model("x", "local-id", "openai-completions", "http://localhost:1234/v1");
    let compat = Compat { request_model_id: Some("wire-id".into()), ..Default::default() };
    let t = convert::target(&routed, &compat, &ResolvedAuth::default()).unwrap();
    assert_eq!(t.service.model.model_name.to_string(), "wire-id");
    routed.api = "cursor-agent".into();
    assert!(convert::target(&routed, &compat, &ResolvedAuth::default()).err().unwrap().contains("cursor-agent"));
}

#[test]
fn transform_drops_foreign_thinking_and_keeps_own() {
    let thinking = Content::Thinking { thinking: "hmm".into(), signature: Some("sig".into()), redacted: false };
    let history = vec![
        user("hi"),
        assistant("openai", "openai-responses", vec![thinking.clone(), Content::Text { text: "a".into() }], StopReason::Stop),
        user("again"),
        assistant("anthropic", "anthropic-messages", vec![thinking.clone(), Content::Text { text: "b".into() }], StopReason::Stop),
    ];
    let target = model("anthropic", "claude", "anthropic-messages", "");
    let out = transform_messages(&history, &target);
    let Message::Assistant { content, .. } = &out[1] else { panic!() };
    assert_eq!(content, &vec![Content::Text { text: "a".into() }]);
    let Message::Assistant { content, .. } = &out[3] else { panic!() };
    assert_eq!(content[0], thinking);
}

#[test]
fn transform_normalizes_tool_ids_consistently() {
    let long = format!("call_abc|{}", "x".repeat(80));
    let history = vec![
        user("go"),
        assistant("openai", "openai-responses", vec![call(&long), call("call_abc|y")], StopReason::ToolUse),
        tool_result(&long, "sunny"),
        tool_result("call_abc|y", "rainy"),
    ];
    let out = transform_messages(&history, &model("anthropic", "claude", "anthropic-messages", ""));
    let Message::Assistant { content, .. } = &out[1] else { panic!() };
    let ids: Vec<&str> = content
        .iter()
        .map(|c| match c {
            Content::ToolCall { id, .. } => id.as_str(),
            _ => panic!(),
        })
        .collect();
    for id in &ids {
        assert!(id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'), "{id}");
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
    let out = transform_messages(&history, &model("openai", "gpt", "openai-completions", ""));
    let Message::Assistant { content, .. } = &out[1] else { panic!() };
    assert!(content.iter().all(|c| matches!(c, Content::ToolCall { id, .. } if id.len() <= 40)));
}

#[test]
fn transform_synthesizes_orphan_results_and_drops_empty() {
    let history = vec![
        user("go"),
        assistant("openai", "openai-completions", vec![call("a"), call("b")], StopReason::ToolUse),
        tool_result("a", "ok"),
        tool_result("zzz", "no call"),
        user("stop"),
        assistant("openai", "openai-completions", vec![Content::Text { text: String::new() }], StopReason::Aborted),
        assistant("openai", "openai-completions", vec![call("c")], StopReason::ToolUse),
    ];
    let out = transform_messages(&history, &model("openai", "gpt", "openai-completions", ""));
    let summary: Vec<String> = out
        .iter()
        .map(|m| match m {
            Message::User { .. } => "user".into(),
            Message::Assistant { .. } => "assistant".into(),
            Message::ToolResult { tool_call_id, is_error, .. } => format!("result:{tool_call_id}:{is_error}"),
        })
        .collect();
    assert_eq!(summary, ["user", "assistant", "result:a:false", "result:b:true", "user", "assistant", "result:c:true"]);
}

#[test]
fn cost_uses_per_million_rates_and_1h_write_premium() {
    let m = model("anthropic", "claude", "anthropic-messages", "");
    let usage = Usage { input: 1_000_000, output: 2_000_000, cache_read: 1_000_000, cache_write: 1_000_000, cost: Cost::default() };
    let c = cost(&m, &usage, 0);
    approx(c.input, 3.0);
    approx(c.output, 30.0);
    approx(c.cache_read, 0.3);
    approx(c.cache_write, 3.75);
    approx(c.total, 37.05);
    // Half the writes are 1h: billed at 2x input instead of the 5m write rate.
    let c = cost(&m, &usage, 500_000);
    approx(c.cache_write, 3.75 / 2.0 + 3.0);
}

#[test]
fn rate_limit_headers_normalize() {
    let h: BTreeMap<String, String> = [
        ("x-ratelimit-remaining-requests", "9"),
        ("anthropic-ratelimit-tokens-remaining", "100"),
        ("retry-after", "2"),
        ("content-type", "json"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let out = rate_limit_headers(&h);
    assert_eq!(out["requests-remaining"], "9");
    assert_eq!(out["tokens-remaining"], "100");
    assert_eq!(out["retry-after"], "2");
    assert_eq!(out.len(), 3);
    assert_eq!(retry_after(&h), Some(std::time::Duration::from_secs(2)));
}

#[tokio::test(flavor = "multi_thread")]
async fn anthropic_messages_text_and_tool_call() {
    let body = named_sse(&[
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
    ]);
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let mut m = model("anthropic", "claude-sonnet-4-5", "anthropic-messages", &base);
    m.reasoning = true;
    let opts = StreamOptions { message_cache: Some(CacheTtl::Short), ..Default::default() };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("sk-ant"))).await;

    let (content, usage, stop, metrics) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(content[0], Content::Thinking { thinking: "Need the tool.".into(), signature: Some("sig-1".into()), redacted: false });
    assert_eq!(text_of(&content), "Checking the weather.");
    assert_eq!(tool_end(&events), ("toolu_01".into(), "get_weather".into(), json!({"city": "Paris"})));
    assert_eq!(content[2], call("toolu_01"));
    assert_eq!((usage.input, usage.output, usage.cache_read, usage.cache_write), (10, 42, 1000, 100));
    approx(usage.cost.total, (10.0 * 3.0 + 42.0 * 15.0 + 1000.0 * 0.3 + 100.0 * 3.75) / 1e6);
    assert_eq!(metrics.http_status, Some(200));
    assert_eq!(metrics.retries, 0);
    assert!(metrics.ttft_ms.is_some());

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1/messages");
    assert_eq!(req.headers["x-api-key"], "sk-ant");
    assert_eq!(req.headers["anthropic-version"], "2023-06-01");
    assert_eq!(req.body["system"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
    let last_msg = req.body["messages"].as_array().unwrap().last().unwrap();
    let last_block = last_msg["content"].as_array().unwrap().last().unwrap();
    assert_eq!(last_block["cache_control"]["type"], "ephemeral");
    assert_eq!(req.body["tools"][0]["name"], "get_weather");
    assert_eq!(req.body["max_tokens"], 32_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_completions_text_and_tool_call() {
    let chunk = |delta: Value, finish: Value| {
        json!({"id": "c1", "object": "chat.completion.chunk", "model": "gpt-4.1", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    };
    let mut body = sse(&[
        chunk(json!({"role": "assistant", "content": "Checking"}), Value::Null),
        chunk(json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]}), Value::Null),
        chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]}), Value::Null),
        chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}), Value::Null),
        chunk(json!({}), json!("tool_calls")),
        json!({"id": "c1", "object": "chat.completion.chunk", "model": "gpt-4.1", "choices": [],
            "usage": {"prompt_tokens": 120, "completion_tokens": 30, "total_tokens": 150, "prompt_tokens_details": {"cached_tokens": 100}}}),
    ]);
    body.push_str("data: [DONE]\n\n");
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model("openai", "gpt-4.1", "openai-completions", &format!("{base}/v1"));
    let opts = StreamOptions { session_id: Some("sess-1".into()), ..Default::default() };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("sk-oa"))).await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(tool_end(&events), ("call_1".into(), "get_weather".into(), json!({"city": "Paris"})));
    let deltas: String = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCallDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, "{\"city\":\"Paris\"}");
    assert_eq!((usage.input, usage.output, usage.cache_read, usage.cache_write), (20, 30, 100, 0));
    approx(usage.cost.total, (20.0 * 3.0 + 30.0 * 15.0 + 100.0 * 0.3) / 1e6);

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1/chat/completions");
    assert_eq!(req.headers["authorization"], "Bearer sk-oa");
    assert_eq!(req.body["model"], "gpt-4.1");
    assert_eq!(req.body["prompt_cache_key"], "sess-1");
    assert_eq!(req.body["messages"][0], json!({"role": "system", "content": "You are helpful."}));
    assert_eq!(req.body["tools"][0]["function"]["name"], "get_weather");
}

#[tokio::test(flavor = "multi_thread")]
async fn openai_responses_text_and_tool_call() {
    let body = sse(&[
        json!({"type": "response.created", "response": {"id": "resp1", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "item_id": "msg_1", "delta": "Checking"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text", "text": "Checking"}]}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_weather", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 1, "item_id": "fc_1", "delta": "{\"city\":\"Paris\"}"}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}),
        json!({"type": "response.completed", "response": {"id": "resp1", "status": "completed", "model": "gpt-5",
            "usage": {"input_tokens": 200, "input_tokens_details": {"cached_tokens": 150}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 220}}}),
    ]);
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model("openai", "gpt-5", "openai-responses", &format!("{base}/v1"));
    let opts = StreamOptions { session_id: Some("sess-2".into()), ..Default::default() };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("sk-resp"))).await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    assert_eq!(tool_end(&events), ("call_1".into(), "get_weather".into(), json!({"city": "Paris"})));
    assert_eq!((usage.input, usage.output, usage.cache_read), (50, 20, 150));
    approx(usage.cost.total, (50.0 * 3.0 + 20.0 * 15.0 + 150.0 * 0.3) / 1e6);

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1/responses");
    assert_eq!(req.headers["authorization"], "Bearer sk-resp");
    assert_eq!(req.body["instructions"], "You are helpful.");
    assert_eq!(req.body["store"], false);
    assert_eq!(req.body["prompt_cache_key"], "sess-2");
}

#[tokio::test(flavor = "multi_thread")]
async fn google_generative_ai_text_and_tool_call() {
    let body = sse(&[
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "Checking"}]}}],
            "usageMetadata": {"promptTokenCount": 300, "candidatesTokenCount": 5, "totalTokenCount": 305}}),
        json!({"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}, "thoughtSignature": "gsig"}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 300, "candidatesTokenCount": 25, "totalTokenCount": 325, "cachedContentTokenCount": 100}}),
    ]);
    let (base, seen) = serve(vec![(200, vec![], body)]).await;
    let m = model("google", "gemini-2.5-flash", "google-generative-ai", &format!("{base}/v1beta"));
    let events = collect(run_stream(&m, &weather_ctx(), &StreamOptions::default(), key("g-key"))).await;

    let (content, usage, stop, _) = done(&events);
    assert_eq!(stop, StopReason::ToolUse);
    assert_eq!(text_of(&content), "Checking");
    let (_, name, args) = tool_end(&events);
    assert_eq!((name.as_str(), args), ("get_weather", json!({"city": "Paris"})));
    assert!(has_signature(&content, "gsig"), "{content:?}");
    assert_eq!((usage.input, usage.output, usage.cache_read), (200, 25, 100));
    approx(usage.cost.total, (200.0 * 3.0 + 25.0 * 15.0 + 100.0 * 0.3) / 1e6);

    let req = &seen.lock().unwrap()[0];
    assert_eq!(req.path, "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse");
    assert_eq!(req.headers["x-goog-api-key"], "g-key");
    assert!(!req.headers.contains_key("authorization"));
    assert_eq!(req.body["tools"][0]["functionDeclarations"][0]["name"], "get_weather");
}

#[tokio::test(flavor = "multi_thread")]
async fn retries_429_honoring_retry_after_then_succeeds() {
    let ok = sse(&[
        json!({"id": "c", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "stop"}]}),
    ]) + "data: [DONE]\n\n";
    let (base, seen) = serve(vec![
        (429, vec![("retry-after", "0"), ("x-ratelimit-remaining-requests", "0")], r#"{"error":"slow down"}"#.into()),
        (200, vec![], ok),
    ])
    .await;
    let m = model("openai", "gpt-4.1", "openai-completions", &format!("{base}/v1"));
    let events = collect(run_stream(&m, &weather_ctx(), &StreamOptions::default(), key("k"))).await;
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
    let m = model("openai", "gpt-4.1", "openai-completions", &format!("{base}/v1"));
    let events = collect(run_stream(&m, &weather_ctx(), &StreamOptions::default(), key("k"))).await;
    let Some(Event::Error { message: Message::Assistant { stop_reason, error, .. }, metrics }) = events.last() else {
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
    let m = model("openai", "gpt-4.1", "openai-completions", "http://127.0.0.1:9/v1");
    let opts = StreamOptions { cancel: Some(token), ..Default::default() };
    let events = collect(run_stream(&m, &weather_ctx(), &opts, key("k"))).await;
    assert!(matches!(events.last(), Some(Event::Error { message: Message::Assistant { stop_reason: StopReason::Aborted, .. }, .. })));

    let m = model("cursor", "x", "cursor-agent", "https://api2.cursor.sh");
    let events = collect(run_stream(&m, &weather_ctx(), &StreamOptions::default(), key("k"))).await;
    let Some(Event::Error { message: Message::Assistant { error: Some(e), .. }, .. }) = events.last() else { panic!() };
    assert!(e.contains("cursor-agent"), "{e}");
}

#[test]
fn claude_oauth_shaping_prefixes_system_and_tools() {
    let mut ctx = weather_ctx();
    ctx.messages.push(assistant("anthropic", "anthropic-messages", vec![call("t1")], StopReason::ToolUse));
    ctx.messages.push(tool_result("t1", "sunny"));
    let auth = ResolvedAuth { system_prefix: Some("You are Claude Code.".into()), tool_prefix: Some("_".into()), ..Default::default() };
    let shaped = shape_context(ctx, &auth);
    assert_eq!(shaped.system[0].text, "You are Claude Code.");
    assert_eq!(shaped.system[1].text, "You are helpful.");
    assert_eq!(shaped.tools[0].name, "_get_weather");
    assert!(matches!(&shaped.messages[1], Message::Assistant { content, .. } if matches!(&content[0], Content::ToolCall { name, .. } if name == "_get_weather")));
    assert!(matches!(&shaped.messages[2], Message::ToolResult { tool_name, .. } if tool_name == "_get_weather"));
    assert_eq!(strip_prefix("_get_weather", "_"), "get_weather");
}
