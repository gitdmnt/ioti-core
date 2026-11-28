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

#[cfg(unix)]
fn mock(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("agy");
    std::fs::write(&path, include_bytes!("antigravity_cli_mock.py")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn acp_tool_continuation_and_user_turn() {
    let dir = tempfile::tempdir().unwrap();
    let cred = credential();
    let mut ctx = context();
    let model = models().remove(0);
    let opts = StreamOptions::default();
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        Host::start_with(&mock(dir.path()), &cred, &ctx),
    )
    .await
    .unwrap()
    .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx.clone(), model.clone());
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        step(Some(host), &cred, &ctx, &opts, &mut run),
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
        step(Some(host), &cred, &ctx, &opts, &mut run),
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
        step(Some(host), &cred, &ctx, &opts, &mut run),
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
    let err = Host::start_with(&dir.path().join("not-installed"), &credential(), &context())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("could not be started"));
    assert!(!err.contains("fake-access"));
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_tool_arguments_never_reach_host() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agy");
    let source = include_str!("antigravity_cli_mock.py")
        .replace("'query': 'abc'", "'query': 123")
        .replace(
            "assert result['id'] == 3 and result['result']['content'][0]['text'] == 'tool answer'",
            "assert result['id'] == 3 and result['result']['isError'] is True",
        );
    std::fs::write(&path, source).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cred = credential();
    let ctx = context();
    let host = tokio::time::timeout(Duration::from_secs(5), Host::start_with(&path, &cred, &ctx))
        .await
        .unwrap()
        .unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, models().remove(0));
    let _host = tokio::time::timeout(
        Duration::from_secs(5),
        step(Some(host), &cred, &ctx, &StreamOptions::default(), &mut run),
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

#[cfg(unix)]
#[tokio::test]
async fn cli_errors_do_not_expose_output() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agy");
    std::fs::write(&path, "#!/bin/sh\nread line\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"message\":\"fake-secret\"}}'\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = Host::start_with(&path, &credential(), &context())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("rejected"));
    assert!(!err.contains("fake-secret"));
}

#[cfg(unix)]
#[tokio::test]
async fn router_stream_uses_the_same_cli_for_tool_continuation() {
    use crate::Llm;
    use futures::StreamExt;
    if std::env::var_os("IOTI_AGY_MOCK_CHILD").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "antigravity_cli::tests::router_stream_uses_the_same_cli_for_tool_continuation",
            ])
            .env("IOTI_AGY_MOCK_CHILD", "1")
            .env("PI_AGY_PATH", mock(dir.path()))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let auth = Arc::new(AuthStore::in_memory());
    auth.insert_oauth("antigravity-cli", credential());
    let model = models().remove(0);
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

#[cfg(unix)]
#[tokio::test]
async fn tool_result_images_are_steered_before_the_mcp_result() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agy");
    let source = include_str!("antigravity_cli_mock.py").replace(
        "            result = json.loads(mcp.readline())",
        "            steer = json.loads(sys.stdin.readline())\n            assert any(p.get('type') == 'image' and p.get('data') == 'aW1hZ2U=' for p in steer['params']['prompt'])\n            rpc(id, {'stopReason': 'cancelled'})\n            id = steer['id']\n            result = json.loads(mcp.readline())\n            assert result['result']['content'][1]['type'] == 'text'",
    );
    std::fs::write(&path, source).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cred = credential();
    let mut ctx = context();
    let host = Host::start_with(&path, &cred, &ctx).await.unwrap();
    let (tx, mut rx) = unbounded_channel();
    let model = models().remove(0);
    let mut run = Run::new(tx.clone(), model.clone());
    let host = tokio::time::timeout(
        Duration::from_secs(5),
        step(Some(host), &cred, &ctx, &StreamOptions::default(), &mut run),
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
        step(Some(host), &cred, &ctx, &StreamOptions::default(), &mut run),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, Event::TextDelta { delta, .. } if delta == "continued"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unannounced_tool_call_is_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agy");
    let source = include_str!("antigravity_cli_mock.py").replace(
        "            update({'sessionUpdate': 'tool_call', 'title': 'mcp_ide-tools_lookup', 'toolCallId': 'native-id', 'status': 'pending', 'kind': 'other'})\n", ""
    );
    std::fs::write(&path, source).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cred = credential();
    let ctx = context();
    let host = Host::start_with(&path, &cred, &ctx).await.unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, models().remove(0));
    let error = tokio::time::timeout(
        Duration::from_secs(15),
        step(Some(host), &cred, &ctx, &StreamOptions::default(), &mut run),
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

#[cfg(unix)]
#[tokio::test]
async fn completed_builtin_tool_stops_the_turn() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agy");
    let source = include_str!("antigravity_cli_mock.py").replace(
        "'toolCallId': 'builtin-id', 'status': 'failed'",
        "'toolCallId': 'builtin-id', 'status': 'completed'",
    );
    std::fs::write(&path, source).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cred = credential();
    let ctx = context();
    let host = Host::start_with(&path, &cred, &ctx).await.unwrap();
    let (tx, mut rx) = unbounded_channel();
    let mut run = Run::new(tx, models().remove(0));
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        step(Some(host), &cred, &ctx, &StreamOptions::default(), &mut run),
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
