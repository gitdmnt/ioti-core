use super::*;
use tokio::sync::mpsc::unbounded_channel;

fn credential() -> OAuthCred {
    OAuthCred {
        access: "fake-access".into(),
        refresh: "fake-refresh".into(),
        expires: oauth::now_ms() + 3_600_000,
        email: Some("fake@example.invalid".into()),
        ..Default::default()
    }
}
/// Gemini 4 Carbon on agy, from the bundled catalog.
fn model() -> Model {
    let dir = tempfile::tempdir().unwrap();
    crate::Catalog::load(&dir.path().join("custom.json"))
        .unwrap()
        .get("antigravity-cli/gemini-4-carbon")
        .unwrap()
}
fn context() -> Context {
    Context {
        system: vec![crate::SystemBlock {
            text: "system".into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![Content::Text {
                text: "use tool".into(),
            }],
            timestamp: 1,
        }],
        tools: vec![crate::ToolDef {
            name: "lookup".into(),
            description: "look up".into(),
            parameters: json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}),
        }],
    }
}

/// The stand-in for agy (`antigravity_cli_mock.sh`) as a program in `dir`, with each `(from, to)` of `changes`
/// replaced in its source.
fn mock(dir: &Path, changes: &[(&str, &str)]) -> std::path::PathBuf {
    // A checkout may have given the file CRLF line ends, which bash does not take.
    let mut source = include_str!("antigravity_cli_mock.sh").replace('\r', "");
    for (from, to) in changes {
        assert!(source.contains(from), "the mock has no {from}");
        source = source.replace(from, to);
    }
    ioti_platform::process::script(&dir.join("agy"), &source).unwrap()
}

#[tokio::test]
async fn acp_tool_continuation_and_user_turn() {
    let dir = tempfile::tempdir().unwrap();
    let cred = credential();
    let mut ctx = context();
    let model = model();
    let opts = StreamOptions::default();
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        Host::start_with(
            &mock(dir.path(), &[]),
            &dir.path().join("s"),
            &cred,
            &ctx,
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx.clone(), model.clone());
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &opts,
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let mut first = None;
    while let Ok(event) = rx.try_recv() {
        if let Event::Done { message, .. } = event {
            first = Some(message);
        }
    }
    let first = first.unwrap();
    let Message::Assistant {
        content,
        stop_reason: StopReason::ToolUse,
        ..
    } = &first
    else {
        panic!("expected tool call")
    };
    assert!(matches!(&content[0], Content::Thinking { thinking, .. } if thinking == "thinking"));
    let Content::ToolCall {
        id,
        name,
        arguments,
    } = &content[1]
    else {
        panic!("missing call")
    };
    assert_eq!(name, "lookup");
    assert_eq!(arguments, &json!({"query":"abc"}));
    let call_id = id.clone();
    ctx.messages.push(first);
    ctx.messages.push(Message::ToolResult {
        tool_call_id: call_id,
        tool_name: "lookup".into(),
        content: vec![Content::Text {
            text: "tool answer".into(),
        }],
        is_error: false,
        timestamp: 2,
    });
    let mut run = Run::new(tx.clone(), model.clone());
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &opts,
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let mut second = None;
    while let Ok(event) = rx.try_recv() {
        if let Event::Done { message, .. } = event {
            second = Some(message);
        }
    }
    let second = second.unwrap();
    assert!(
        matches!(&second, Message::Assistant { content, usage, stop_reason: StopReason::Stop, .. } if matches!(&content[0], Content::Text {text} if text == "continued") && usage.input == 3 && usage.output == 4)
    );
    ctx.messages.push(second);
    ctx.messages.push(Message::User {
        content: vec![Content::Text {
            text: "next user".into(),
        }],
        timestamp: 3,
    });
    let mut run = Run::new(tx, model);
    let _host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &opts,
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, Event::TextDelta {delta, ..} if delta == "next answer"))
    );
}

#[tokio::test]
async fn absent_cli_is_reported_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let err = Host::start_with(
        &dir.path().join("not-installed"),
        &dir.path().join("s"),
        &credential(),
        &context(),
        None,
    )
    .await
    .err()
    .unwrap()
    .to_string();
    assert!(err.contains("could not be started"));
    assert!(!err.contains("fake-access"));
}

#[tokio::test]
async fn invalid_tool_arguments_never_reach_host() {
    let dir = tempfile::tempdir().unwrap();
    let path = mock(
        dir.path(),
        &[
            (r#""query":"abc""#, r#""query":123"#),
            (r#"*'"text":"tool answer"'*"#, r#"*'"isError":true'*"#),
        ],
    );
    let cred = credential();
    let ctx = context();
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        Host::start_with(&path, &dir.path().join("s"), &cred, &ctx, None),
    )
    .await
    .unwrap()
    .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, model());
    let _host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &StreamOptions::default(),
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ToolCallStart { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Done {
            message: Message::Assistant {
                stop_reason: StopReason::Stop,
                ..
            },
            ..
        }
    )));
}

#[tokio::test]
async fn cli_errors_do_not_expose_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = ioti_platform::process::script(
        &dir.path().join("agy"),
        r#"read line
printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"message":"fake-secret"}}'"#,
    )
    .unwrap();
    let err = Host::start_with(
        &path,
        &dir.path().join("s"),
        &credential(),
        &context(),
        None,
    )
    .await
    .err()
    .unwrap()
    .to_string();
    assert!(err.contains("rejected"));
    assert!(!err.contains("fake-secret"));
}

#[tokio::test]
async fn router_stream_uses_the_same_cli_for_tool_continuation() {
    use crate::Llm;
    use futures::StreamExt;
    if std::env::var_os("IOTI_AGY_MOCK_CHILD").is_none() {
        let dir = tempfile::tempdir().unwrap();
        // The host wants `nc` on PATH before it starts agy. The mock uses none: a stand-in in front of PATH
        // lets the test run where none is installed.
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        ioti_platform::process::script(&tools.join("nc"), "exit 0").unwrap();
        let path = std::env::join_paths(
            std::iter::once(tools).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let status = ioti_platform::process::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "antigravity_cli::tests::router_stream_uses_the_same_cli_for_tool_continuation",
            ])
            .env("IOTI_AGY_MOCK_CHILD", "1")
            .env("PATH", path)
            .env("PI_AGY_PATH", mock(dir.path(), &[]))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let auth = Arc::new(AuthStore::in_memory());
    auth.insert_oauth("antigravity-cli", credential());
    let model = model();
    let router = crate::Router::new(
        Arc::new(crate::Catalog::from_models(vec![model.clone()])),
        auth,
    )
    .unwrap();
    let mut ctx = context();
    let opts = StreamOptions {
        session_id: Some("session-1".into()),
        ..Default::default()
    };
    let first: Vec<Event> = tokio::time::timeout(
        Duration::from_secs(5),
        router.stream(&model, &ctx, &opts).collect(),
    )
    .await
    .unwrap();
    let message = first
        .into_iter()
        .find_map(|e| match e {
            Event::Done { message, .. } => Some(message),
            _ => None,
        })
        .unwrap();
    let Message::Assistant {
        content,
        stop_reason: StopReason::ToolUse,
        ..
    } = &message
    else {
        panic!("expected tool call")
    };
    let id = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    ctx.messages.push(message);
    ctx.messages.push(Message::ToolResult {
        tool_call_id: id,
        tool_name: "lookup".into(),
        content: vec![Content::Text {
            text: "tool answer".into(),
        }],
        is_error: false,
        timestamp: 2,
    });
    let second: Vec<Event> = tokio::time::timeout(
        Duration::from_secs(5),
        router.stream(&model, &ctx, &opts).collect(),
    )
    .await
    .unwrap();
    assert!(
        second
            .iter()
            .any(|e| matches!(e, Event::TextDelta { delta, .. } if delta == "continued"))
    );
    assert!(second.iter().any(|e| matches!(
        e,
        Event::Done {
            message: Message::Assistant {
                stop_reason: StopReason::Stop,
                ..
            },
            ..
        }
    )));
}

/// Runs the `use tool` turn on a mock whose `initialize` answers `init` and whose steering prompt must
/// match `steer_check`, then answers the tool call with `result`.
async fn steer_tool_result(init: &str, steer_check: &str, result: Vec<Content>) {
    let dir = tempfile::tempdir().unwrap();
    let steer = format!(
        r#"        IFS= read -r steer
        [[ $steer == {steer_check} ]]
        rpc "$id" '{{"stopReason":"cancelled"}}'
        [[ $steer =~ $id_re ]]
        id=${{BASH_REMATCH[1]}}
        IFS= read -r result <&3
"#
    );
    let init_line = format!("      rpc \"$id\" '{init}'\n");
    let path = mock(
        dir.path(),
        &[
            ("        IFS= read -r result <&3\n", steer.as_str()),
            (
                "      rpc \"$id\" '{\"protocolVersion\":1,\"agentCapabilities\":{}}'\n",
                init_line.as_str(),
            ),
        ],
    );
    let cred = credential();
    let mut ctx = context();
    let host = Host::start_with(&path, &dir.path().join("s"), &cred, &ctx, None)
        .await
        .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let model = model();
    let mut run = Run::new(tx.clone(), model.clone());
    let opts = StreamOptions::default();
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &opts,
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let first = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|e| match e {
            Event::Done { message, .. } => Some(message),
            _ => None,
        })
        .unwrap();
    let Message::Assistant { content, .. } = &first else {
        panic!("missing assistant")
    };
    let id = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    ctx.messages.push(first);
    ctx.messages.push(Message::ToolResult {
        tool_call_id: id,
        tool_name: "lookup".into(),
        content: result,
        is_error: false,
        timestamp: 2,
    });
    let mut run = Run::new(tx, model);
    tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &opts,
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::TextDelta { delta, .. } if delta == "continued"))
    );
}

fn tool_audio() -> Vec<Content> {
    vec![
        Content::Text {
            text: "tool answer".into(),
        },
        Content::Audio {
            mime_type: "audio/wav".into(),
            data: "UklGRg==".into(),
        },
    ]
}

/// agy that advertises `promptCapabilities.audio` gets tool audio as an ACP `audio` block.
#[tokio::test]
async fn tool_result_audio_is_steered_to_an_agy_that_takes_audio() {
    steer_tool_result(
        r#"{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"audio":true}}}"#,
        r#"*'{"type":"audio","data":"UklGRg==","mimeType":"audio/wav"}'*"#,
        tool_audio(),
    )
    .await;
}

/// agy older than 1.5.27 advertises no audio: the steering prompt carries the note instead.
#[tokio::test]
async fn an_agy_without_audio_gets_the_note() {
    steer_tool_result(
        r#"{"protocolVersion":1,"agentCapabilities":{}}"#,
        r#"*'"text":"[audio omitted: this model does not accept audio]"'*"#,
        tool_audio(),
    )
    .await;
}

/// A model the catalog lists without audio gets the note before agy sees the history.
#[test]
fn audio_is_dropped_for_agy_models_without_audio() {
    let mut ctx = Context {
        messages: vec![Message::User {
            content: tool_audio(),
            timestamp: 1,
        }],
        ..Default::default()
    };
    let mut claude = model();
    claude.input.retain(|i| i != "audio");
    omit_unaccepted_audio(&mut ctx, &claude);
    assert_eq!(
        ctx.messages[0],
        Message::User {
            content: vec![
                Content::Text {
                    text: "tool answer".into()
                },
                Content::Text {
                    text: crate::AUDIO_OMITTED.into()
                },
            ],
            timestamp: 1,
        }
    );
    let mut ctx = Context {
        messages: vec![Message::User {
            content: tool_audio(),
            timestamp: 1,
        }],
        ..Default::default()
    };
    omit_unaccepted_audio(&mut ctx, &model());
    assert!(matches!(
        &ctx.messages[0],
        Message::User { content, .. } if matches!(content[1], Content::Audio { .. })
    ));
}

#[tokio::test]
async fn tool_result_images_are_steered_before_the_mcp_result() {
    let dir = tempfile::tempdir().unwrap();
    // Before the tool result the host steers with the images; the steering prompt takes over the turn.
    let path = mock(
        dir.path(),
        &[(
            "        IFS= read -r result <&3\n",
            r#"        IFS= read -r steer
        [[ $steer == *'"type":"image"'* && $steer == *'"data":"aW1hZ2U="'* ]]
        rpc "$id" '{"stopReason":"cancelled"}'
        [[ $steer =~ $id_re ]]
        id=${BASH_REMATCH[1]}
        IFS= read -r result <&3
        [[ $result == *'[Images delivered in the matching tool_result prompt block for '* ]]
"#,
        )],
    );
    let cred = credential();
    let mut ctx = context();
    let host = Host::start_with(&path, &dir.path().join("s"), &cred, &ctx, None)
        .await
        .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let model = model();
    let mut run = Run::new(tx.clone(), model.clone());
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &StreamOptions::default(),
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let first = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|e| match e {
            Event::Done { message, .. } => Some(message),
            _ => None,
        })
        .unwrap();
    let Message::Assistant { content, .. } = &first else {
        panic!("missing assistant")
    };
    let id = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    ctx.messages.push(first);
    ctx.messages.push(Message::ToolResult {
        tool_call_id: id,
        tool_name: "lookup".into(),
        content: vec![
            Content::Text {
                text: "tool answer".into(),
            },
            Content::Image {
                mime_type: "image/png".into(),
                data: "aW1hZ2U=".into(),
            },
        ],
        is_error: false,
        timestamp: 2,
    });
    let mut run = Run::new(tx, model);
    let _host = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &StreamOptions::default(),
            &mut run,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::TextDelta { delta, .. } if delta == "continued"))
    );
}

#[tokio::test]
async fn unannounced_tool_call_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = mock(
        dir.path(),
        &[(
            r#"update '{"sessionUpdate":"tool_call","title":"mcp_ide-tools_lookup","toolCallId":"native-id","status":"pending","kind":"other"}'"#,
            "",
        )],
    );
    let cred = credential();
    let ctx = context();
    let host = Host::start_with(&path, &dir.path().join("s"), &cred, &ctx, None)
        .await
        .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, model());
    let error = tokio::time::timeout(
        Duration::from_secs(15),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &StreamOptions::default(),
            &mut run,
        ),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert!(error.to_string().contains("did not announce"));
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::ToolCallStart { .. }))
    );
}

#[tokio::test]
async fn completed_builtin_tool_stops_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = mock(
        dir.path(),
        &[(
            r#""toolCallId":"builtin-id","status":"failed""#,
            r#""toolCallId":"builtin-id","status":"completed""#,
        )],
    );
    let cred = credential();
    let ctx = context();
    let host = Host::start_with(&path, &dir.path().join("s"), &cred, &ctx, None)
        .await
        .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, model());
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        step(
            Some(host),
            None,
            &dir.path().join("s"),
            &cred,
            &ctx,
            &StreamOptions::default(),
            &mut run,
        ),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert!(error.to_string().contains("built-in tools"));
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::ToolCallStart { .. }))
    );
}

#[test]
fn agy_models_come_from_the_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = crate::Catalog::load(&dir.path().join("custom.json")).unwrap();
    let agy: Vec<Model> = catalog
        .all()
        .into_iter()
        .filter(|m| m.provider == "antigravity-cli")
        .collect();
    assert!(agy.len() >= 9, "{}", agy.len());
    for m in &agy {
        assert_eq!(m.api, "antigravity-acp", "{}", m.id);
        assert_eq!(m.base_url, "https://antigravity.google", "{}", m.id);
    }
    let banana = catalog.get("antigravity-cli/gemini-nano-banana-3").unwrap();
    assert!(banana.is_image());
    assert_eq!(banana.name, "Nano Banana 3");
    let carbon = catalog.get("antigravity-cli/gemini-4-carbon").unwrap();
    assert!(!carbon.is_image() && carbon.reasoning);
    // The levels agy offers come from the catalog rows (pi-catalog `thinking`).
    let neon = catalog.get("antigravity-cli/gemini-4-neon").unwrap();
    let thinking = crate::thinking::thinking(&neon, &catalog.compat(&neon)).unwrap();
    assert_eq!(thinking.default_level, Some(crate::Effort::High));
    assert!(thinking.efforts.contains(&crate::Effort::Xhigh));
}

#[tokio::test]
async fn image_session_returns_the_saved_images() {
    let dir = tempfile::tempdir().unwrap();
    let source = include_str!("antigravity_cli_image_mock.sh").replace('\r', "");
    let agy = ioti_platform::process::script(&dir.path().join("agy"), &source).unwrap();
    let req = crate::ImageRequest {
        prompt: "a fox".into(),
        count: 2,
        ..Default::default()
    };
    let prompt = image::prompt(&req, Some("16:9".into()));
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        image::run(&agy, &credential(), &prompt),
    )
    .await
    .unwrap()
    .unwrap();
    let data: Vec<&[u8]> = out.images.iter().map(|i| i.data.as_slice()).collect();
    assert_eq!(
        data,
        [
            b"\x89PNG\r\n\x1a\nfirst".as_slice(),
            b"\x89PNG\r\n\x1a\nsecond".as_slice()
        ]
    );
    assert!(out.images.iter().all(|i| i.mime_type == "image/png"));
    assert_eq!(out.text.as_deref(), Some("Made two foxes."));
}

#[test]
fn one_image_prompt_calls_the_tool_once() {
    let req = crate::ImageRequest {
        prompt: "a fox".into(),
        count: 1,
        ..Default::default()
    };
    let text = image::prompt(&req, None);
    assert!(text.starts_with("Call `generate_image` exactly once with these arguments"));
    assert!(
        text.ends_with(r#"{"Prompt":"a fox","ImageName":"image"}"#),
        "{text}"
    );
}

/// The stand-in that resumes sessions (`antigravity_cli_resume_mock.sh`), in `dir`.
fn resume_mock(dir: &Path) -> std::path::PathBuf {
    let source = include_str!("antigravity_cli_resume_mock.sh").replace('\r', "");
    ioti_platform::process::script(&dir.join("agy"), &source).unwrap()
}

fn user(text: &str) -> Message {
    Message::User {
        content: vec![Content::Text { text: text.into() }],
        timestamp: 1,
    }
}

fn reply(text: &str) -> Message {
    Message::Assistant {
        content: vec![Content::Text { text: text.into() }],
        provider: "antigravity-cli".into(),
        model: "gemini-4-carbon".into(),
        api: "antigravity-acp".into(),
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error: None,
        timestamp: 2,
    }
}

/// The requests the resume stand-in logged beside `dir`.
fn requests(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.parent().unwrap().join("requests.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn methods(requests: &[Value]) -> Vec<&str> {
    requests
        .iter()
        .map(|r| r["method"].as_str().unwrap_or(""))
        .collect()
}

/// The reply of one `step` that starts or resumes agy in `dir`, and the host it leaves.
async fn turn(agy: &Path, dir: &Path, ctx: &Context, opts: &StreamOptions) -> (Host, Message) {
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, model());
    let host = tokio::time::timeout(
        Duration::from_secs(20),
        step(None, Some(agy), dir, &credential(), ctx, opts, &mut run),
    )
    .await
    .unwrap()
    .unwrap();
    let message = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|e| match e {
            Event::Done { message, .. } => Some(message),
            _ => None,
        })
        .unwrap();
    (host, message)
}

fn prompt_text(request: &Value) -> String {
    request["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect()
}

#[tokio::test]
async fn restarted_agy_resumes_the_session_and_sends_only_the_new_input() {
    let dir = tempfile::tempdir().unwrap();
    let agy = resume_mock(dir.path());
    let session = dir.path().join("thread-1");
    let opts = StreamOptions {
        reasoning: Some(crate::Effort::High),
        ..Default::default()
    };
    let mut ctx = context();
    ctx.messages = vec![user("hello")];
    let (host, first) = turn(&agy, &session, &ctx, &opts).await;
    assert!(
        matches!(&first, Message::Assistant { content, .. } if matches!(&content[0], Content::Text { text } if text == "answer"))
    );
    host.stop().await;
    let saved = resume::Saved::load(&session).unwrap();
    assert_eq!((saved.session.as_str(), saved.count), ("s-1", 2));
    // A conversation agy kept for another session (a summary, say) goes before the resume.
    let conversations = session.join("antigravity-cli").join("conversations");
    std::fs::write(conversations.join("other.db"), "").unwrap();
    std::fs::create_dir_all(session.join("antigravity-cli").join("brain").join("other")).unwrap();

    ctx.messages.push(first);
    ctx.messages.push(user("again"));
    let before = requests(&session).len();
    let (host, _) = turn(&agy, &session, &ctx, &opts).await;
    host.stop().await;
    let log = requests(&session);
    let after = &log[before..];
    assert_eq!(
        methods(after),
        [
            "initialize",
            "session/resume",
            "session/set_config_option",
            "session/set_config_option",
            "session/prompt"
        ]
    );
    assert_eq!(after[1]["params"]["sessionId"], "s-1");
    // agy resumes on its default model and level: both are set again.
    assert_eq!(after[2]["params"]["configId"], "model");
    assert_eq!(after[2]["params"]["value"], "gemini-4-carbon");
    assert_eq!(after[3]["params"]["configId"], "thought_level");
    assert_eq!(after[3]["params"]["value"], "high");
    assert_eq!(prompt_text(&after[4]), "again");
    assert!(conversations.join("s-1.db").exists());
    assert!(!conversations.join("other.db").exists());
    assert!(
        !session
            .join("antigravity-cli")
            .join("brain")
            .join("other")
            .exists()
    );
    assert_eq!(resume::Saved::load(&session).unwrap().count, 4);
}

#[tokio::test]
async fn failed_resume_replays_the_history_in_a_new_session() {
    let dir = tempfile::tempdir().unwrap();
    let agy = resume_mock(dir.path());
    let session = dir.path().join("thread-1");
    let opts = StreamOptions::default();
    let mut ctx = context();
    ctx.messages = vec![user("hello")];
    let (host, first) = turn(&agy, &session, &ctx, &opts).await;
    host.stop().await;
    // agy lost the conversation: session/resume fails with -32603.
    std::fs::remove_file(
        session
            .join("antigravity-cli")
            .join("conversations")
            .join("s-1.db"),
    )
    .unwrap();
    std::fs::write(session.join("workspace").join("left-over"), "").unwrap();
    ctx.messages.push(first);
    ctx.messages.push(user("again"));
    let before = requests(&session).len();
    let (host, _) = turn(&agy, &session, &ctx, &opts).await;
    host.stop().await;
    let log = requests(&session);
    let after = &log[before..];
    assert_eq!(
        methods(after),
        [
            "initialize",
            "session/resume",
            "initialize",
            "session/new",
            "session/set_config_option",
            "session/prompt"
        ]
    );
    let prompt = prompt_text(&after[5]);
    assert!(prompt.starts_with("<conversation-checkpoint>"), "{prompt}");
    assert!(
        prompt.contains("hello") && prompt.ends_with("again"),
        "{prompt}"
    );
    // The directory started over for the new session.
    assert!(!session.join("workspace").join("left-over").exists());
    assert_eq!(resume::Saved::load(&session).unwrap().session, "s-2");
}

#[tokio::test]
async fn changed_history_or_system_prompt_starts_a_new_session() {
    let dir = tempfile::tempdir().unwrap();
    let agy = resume_mock(dir.path());
    let session = dir.path().join("thread-1");
    let opts = StreamOptions::default();
    let mut ctx = context();
    ctx.messages = vec![user("hello")];
    let (host, _) = turn(&agy, &session, &ctx, &opts).await;
    host.stop().await;
    // A compaction rewrote the history.
    let mut compacted = context();
    compacted.messages = vec![user("summary"), reply("ok"), user("again")];
    let before = requests(&session).len();
    let (host, answer) = turn(&agy, &session, &compacted, &opts).await;
    host.stop().await;
    assert!(!methods(&requests(&session)[before..]).contains(&"session/resume"));
    let saved = resume::Saved::load(&session).unwrap();
    assert!(
        saved
            .resumes(&system_prompt(&compacted), &compacted.messages[..1])
            .is_none()
    );
    let mut other = compacted.clone();
    other.messages.push(answer.clone());
    other.messages.push(user("more"));
    assert_eq!(
        saved.resumes(&system_prompt(&compacted), &other.messages),
        Some(4)
    );
    // The same history under another system prompt.
    other.system[0].text = "changed".into();
    assert!(
        saved
            .resumes(&system_prompt(&other), &other.messages)
            .is_none()
    );
    // Only user input may follow what the session has.
    let mut tool = compacted.clone();
    tool.messages.push(answer);
    tool.messages.push(Message::ToolResult {
        tool_call_id: "x".into(),
        tool_name: "lookup".into(),
        content: vec![],
        is_error: false,
        timestamp: 3,
    });
    assert!(
        saved
            .resumes(&system_prompt(&tool), &tool.messages)
            .is_none()
    );
}

#[tokio::test]
async fn a_replay_over_the_limit_goes_with_its_older_part_summarized() {
    let dir = tempfile::tempdir().unwrap();
    let agy = resume_mock(dir.path());
    let session = dir.path().join("thread-1");
    let mut ctx = context();
    ctx.messages = vec![
        user("first question"),
        reply(&"a".repeat(120_000)),
        user("second question"),
        reply(&"b".repeat(120_000)),
        user("third question"),
        reply(&"c".repeat(60_000)),
        user("newest"),
    ];
    let opts = StreamOptions {
        tail_reminder: Some("reminder".into()),
        ..Default::default()
    };
    let (host, message) = turn(&agy, &session, &ctx, &opts).await;
    host.stop().await;
    let log = requests(&session);
    let prompts: Vec<&Value> = log
        .iter()
        .filter(|r| r["method"] == "session/prompt")
        .collect();
    for prompt in &prompts {
        assert!(prompt_text(prompt).len() < condense::LIMIT);
    }
    // The 240 KB before the newest history go to a summarizing session in two parts.
    let (summarizing, main): (Vec<&Value>, Vec<&Value>) = prompts
        .into_iter()
        .partition(|p| p["params"]["sessionId"] == "s-2");
    assert_eq!(summarizing.len(), 2);
    assert!(prompt_text(summarizing[0]).contains("Reply only with OK"));
    assert!(prompt_text(summarizing[1]).contains("Reply with the summary only"));
    assert_eq!(main.len(), 1);
    let text = prompt_text(main[0]);
    assert!(text.contains("SUMMARY-TEXT"));
    assert!(text.contains(&"c".repeat(60_000)) && text.contains("third question"));
    assert!(!text.contains(&"a".repeat(1_000)));
    assert!(
        text.ends_with("newestreminder"),
        "{}",
        &text[text.len() - 50..]
    );
    // The summary's requests count in the turn's usage.
    assert!(matches!(message, Message::Assistant { usage, .. } if usage.input == 3));
    // The summarizing session goes when the directory is next opened.
    ctx.messages.push(message);
    ctx.messages.push(user("after"));
    let (host, _) = turn(&agy, &session, &ctx, &opts).await;
    host.stop().await;
    let conversations: Vec<String> =
        std::fs::read_dir(session.join("antigravity-cli").join("conversations"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
    assert_eq!(conversations, ["s-1.db"]);
}

#[test]
fn chunks_split_long_text_at_character_boundaries() {
    let long = "あ".repeat(100);
    let blocks = vec![
        json!({"type":"text","text":"ab"}),
        json!({"type":"text","text":long}),
        json!({"type":"image","data":"x","mimeType":"image/png"}),
    ];
    let chunks = condense::chunks(blocks, 100);
    assert!(chunks.iter().all(|c| condense::text_size(c) <= 100));
    let text: String = chunks
        .iter()
        .flatten()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(text, format!("ab{long}"));
    assert_eq!(chunks.last().unwrap().last().unwrap()["type"], "image");
}

#[test]
fn sessions_of_deleted_conversations_are_removed() {
    let root = tempfile::tempdir().unwrap();
    let sessions = Sessions::new(Some(root.path().to_owned()));
    for key in ["thread-1", "thread-2", "default", "a/b"] {
        let dir = sessions.dir(key).unwrap();
        assert_eq!(dir.parent().unwrap(), root.path());
        std::fs::create_dir_all(dir.join("antigravity-cli")).unwrap();
        std::fs::write(dir.with_extension("json"), "{}").unwrap();
    }
    sessions.retain(["thread-1".to_owned(), "a/b".to_owned()]);
    let mut left: Vec<String> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    let hashed = sessions
        .dir("a/b")
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut expected = vec![
        hashed.clone(),
        format!("{hashed}.json"),
        "thread-1".to_owned(),
        "thread-1.json".to_owned(),
    ];
    expected.sort();
    assert_eq!(left, expected);
    sessions.clear();
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}
