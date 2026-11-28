use super::*;

pub(super) async fn step(
    previous: Option<Host>,
    credential: &OAuthCred,
    ctx: &Context,
    opts: &StreamOptions,
    run: &mut Run,
) -> Result<Host> {
    let usable = previous.as_ref().is_some_and(|host| {
        host.touched.elapsed() < IDLE && host.refresh == credential.refresh && host.tools == ctx.tools && host.system == ctx.system && ctx.messages.starts_with(&host.transcript) && match &host.pending {
            Some(pending) => host.model_id == run.model.id && host.effort == opts.reasoning && pending.since.elapsed() < Duration::from_secs(150) && matches!(ctx.messages.get(host.transcript.len()), Some(Message::ToolResult { tool_call_id, .. }) if *tool_call_id == pending.call_id) && ctx.messages[host.transcript.len()+1..].iter().all(|m| matches!(m, Message::User { .. })),
            None => ctx.messages[host.transcript.len()..].iter().all(|m| matches!(m, Message::User { .. })),
        }
    });
    let mut host = if usable {
        previous.unwrap()
    } else {
        drop(previous);
        Host::start(credential, ctx).await?
    };
    let default_level = if run.model.id == "gemini-4-neon" {
        "high"
    } else {
        "medium"
    };
    let requested = opts.reasoning.map(|e| match e {
        crate::Effort::Off | crate::Effort::Minimal => default_level,
        crate::Effort::Max => {
            if matches!(run.model.id.as_str(), "gemini-4-hydrogen" | "gemini-4-neon") {
                "xhigh"
            } else {
                "high"
            }
        }
        crate::Effort::Xhigh
            if !matches!(run.model.id.as_str(), "gemini-4-hydrogen" | "gemini-4-neon") =>
        {
            "high"
        }
        _ => e.as_str(),
    });
    let advertised = host
        .config
        .as_array()
        .and_then(|options| options.iter().find(|o| o["id"] == "model"))
        .and_then(|o| o["options"].as_array());
    let accepts =
        |value: &str| advertised.is_none_or(|options| options.iter().any(|o| o["value"] == value));
    let mut model_value = run.model.id.clone();
    if !accepts(&model_value) {
        for level in [requested, Some(default_level)].into_iter().flatten() {
            let candidate = format!("{}-{level}", run.model.id);
            if accepts(&candidate) {
                model_value = candidate;
                break;
            }
        }
    }
    if host.model != model_value {
        let id = host
            .request(
                "session/set_config_option",
                json!({"sessionId":host.session,"configId":"model","value":model_value}),
            )
            .await?;
        let response = host.wait_response(id).await?;
        if response["configOptions"].is_array() {
            host.config = response["configOptions"].clone();
        }
        host.model = model_value.clone();
        host.model_id.clone_from(&run.model.id);
        host.effort = None;
    }
    if host.effort != opts.reasoning {
        if let Some(level) =
            requested.filter(|_| model_value == run.model.id && run.model.reasoning)
        {
            let id = host
                .request(
                    "session/set_config_option",
                    json!({"sessionId":host.session,"configId":"thought_level","value":level}),
                )
                .await?;
            host.wait_response(id).await?;
        }
        host.effort = opts.reasoning;
    }
    let mut offset = if usable { host.transcript.len() } else { 0 };
    if let Some(pending) = host.pending.take() {
        let Message::ToolResult {
            content,
            is_error,
            tool_name,
            ..
        } = &ctx.messages[offset]
        else {
            unreachable!()
        };
        offset += 1;
        let mut steer = Vec::new();
        let images: Vec<Value> = content
            .iter()
            .filter(|c| matches!(c, Content::Image { .. }))
            .filter_map(mcp_content)
            .collect();
        if !images.is_empty() {
            steer.push(json!({"type":"text","text":format!("<tool_result id={} name={} error={is_error}>", json!(pending.call_id), json!(tool_name))}));
            steer.extend(images);
            steer.push(json!({"type":"text","text":"</tool_result>"}));
        }
        steer.extend(replay(&ctx.messages[offset..]));
        if !steer.is_empty() {
            let old = host
                .prompt_id
                .ok_or_else(|| anyhow!("Antigravity CLI lost its pending turn"))?;
            let new = host
                .request(
                    "session/prompt",
                    json!({"sessionId":host.session,"prompt":steer}),
                )
                .await?;
            tokio::time::timeout(Duration::from_secs(30), host.wait_response(old))
                .await
                .map_err(|_| anyhow!("Antigravity CLI did not accept steering"))??;
            host.prompt_id = Some(new);
        }
        let mut blocks: Vec<Value> = content
            .iter()
            .filter(|c| matches!(c, Content::Text { .. }))
            .filter_map(mcp_content)
            .collect();
        if content.iter().any(|c| matches!(c, Content::Image { .. })) {
            blocks.push(json!({"type":"text","text":format!("[Images delivered in the matching tool_result prompt block for {}]", pending.call_id)}));
        }
        host.mcp_reply(json!({"jsonrpc":"2.0","id":pending.request_id,"result":{"content":blocks,"isError":is_error}})).await?;
        offset = ctx.messages.len();
    }
    if host.prompt_id.is_none() {
        let mut prompt = replay(&ctx.messages[offset..]);
        if let Some(reminder) = opts.tail_reminder.as_ref().filter(|s| !s.trim().is_empty()) {
            prompt.push(json!({"type":"text","text":reminder}));
        }
        if prompt.is_empty() {
            bail!("Antigravity CLI has nothing to send");
        }
        host.prompt_id = Some(
            host.request(
                "session/prompt",
                json!({"sessionId":host.session,"prompt":prompt}),
            )
            .await?,
        );
    }
    let mut content = Vec::new();
    let mut usage = Usage::default();
    let mut candidate: Option<(Value, String, Value)> = None;
    let mut announced = HashMap::<String, usize>::new();
    loop {
        let incoming = if candidate.is_some() {
            tokio::time::timeout(Duration::from_secs(10), host.next())
                .await
                .map_err(|_| anyhow!("Antigravity CLI did not announce its tool call"))??
        } else {
            host.next().await?
        };
        match incoming {
            Incoming::Mcp(value) => {
                if let Some((request_id, name, arguments)) = host.mcp_message(value).await? {
                    if host.prompt_id.is_none() || host.pending.is_some() {
                        bail!("Antigravity CLI requested a tool outside an active turn");
                    }
                    if candidate.replace((request_id, name, arguments)).is_some() {
                        bail!("Antigravity CLI requested concurrent tools");
                    }
                }
            }
            Incoming::Acp(value) => {
                if value["method"] == "session/update"
                    && value["params"]["sessionId"].as_str() == Some(host.session.as_str())
                {
                    let update = &value["params"]["update"];
                    let label = update["name"].as_str().or(update["title"].as_str());
                    if matches!(
                        update["sessionUpdate"].as_str(),
                        Some("tool_call" | "tool_call_update")
                    ) && update["status"] == "completed"
                        && !label.is_some_and(|l| {
                            l.starts_with(HOST_TOOLS) || l.starts_with(&format!("Run {HOST_TOOLS}"))
                        })
                    {
                        // The hook should have denied it; stop agy before it runs more.
                        bail!("Antigravity CLI ran one of its built-in tools");
                    }
                    if update["sessionUpdate"] == "tool_call"
                        && let Some(label) = label
                        && let Some((_, name)) = label.split_once(HOST_TOOLS)
                    {
                        let name = name.split_whitespace().next().unwrap_or("");
                        *announced.entry(name.to_owned()).or_default() += 1;
                    }
                    if let Some(text) = update["content"]["text"].as_str() {
                        match update["sessionUpdate"].as_str() {
                            Some("agent_message_chunk") => {
                                append_delta(run, &mut content, text, false)
                            }
                            Some("agent_thought_chunk") => {
                                append_delta(run, &mut content, text, true)
                            }
                            _ => {}
                        }
                    }
                } else if value.get("method").is_none() && value["id"].as_u64() == host.prompt_id {
                    if value.get("error").is_some() {
                        bail!("Antigravity CLI prompt failed");
                    }
                    let result = &value["result"];
                    host.prompt_id = None;
                    let stop = match result["stopReason"].as_str() {
                        Some("end_turn") => StopReason::Stop,
                        Some("max_tokens") | Some("max_turn_requests") => StopReason::Length,
                        Some("cancelled") => bail!("Antigravity CLI cancelled the request"),
                        _ => bail!("Antigravity CLI returned an unknown stop reason"),
                    };
                    let counts = &result["usage"];
                    usage.input = counts["inputTokens"].as_u64().unwrap_or(0);
                    usage.output = counts["outputTokens"].as_u64().unwrap_or(0);
                    usage.cache_read = counts["cachedReadTokens"].as_u64().unwrap_or(0);
                    usage.cache_write = counts["cachedWriteTokens"].as_u64().unwrap_or(0);
                    finish(&mut host, ctx, run, content, usage, stop);
                    return Ok(host);
                } else {
                    host.acp_request(&value).await?;
                }
            }
        }
        if let Some((_, name, _)) = &candidate
            && announced.get(name).copied().unwrap_or(0) > 0
        {
            let (request_id, name, arguments) = candidate.take().unwrap();
            let id = format!("agy_{}", oauth::uuid_v4().replace('-', ""));
            let index = content.len();
            run.send(Event::ToolCallStart {
                index,
                id: id.clone(),
                name: name.clone(),
            });
            run.send(Event::ToolCallDelta {
                index,
                delta: arguments.to_string(),
            });
            run.send(Event::ToolCallEnd {
                index,
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            });
            content.push(Content::ToolCall {
                id: id.clone(),
                name,
                arguments,
            });
            host.pending = Some(Pending {
                request_id,
                call_id: id,
                since: Instant::now(),
            });
            finish(&mut host, ctx, run, content, usage, StopReason::ToolUse);
            return Ok(host);
        }
    }
}

fn append_delta(run: &Run, content: &mut Vec<Content>, text: &str, thinking: bool) {
    if text.is_empty() {
        return;
    }
    let compatible = matches!(
        (content.last(), thinking),
        (Some(Content::Text { .. }), false) | (Some(Content::Thinking { .. }), true)
    );
    if !compatible {
        content.push(if thinking {
            Content::Thinking {
                thinking: String::new(),
                signature: None,
                redacted: false,
            }
        } else {
            Content::Text {
                text: String::new(),
            }
        });
    }
    let index = content.len() - 1;
    if let Some(last) = content.last_mut() {
        match last {
            Content::Text { text: value } => value.push_str(text),
            Content::Thinking {
                thinking: value, ..
            } => value.push_str(text),
            _ => {}
        }
    }
    run.send(if thinking {
        Event::ThinkingDelta {
            index,
            delta: text.into(),
        }
    } else {
        Event::TextDelta {
            index,
            delta: text.into(),
        }
    });
}

fn finish(
    host: &mut Host,
    ctx: &Context,
    run: &mut Run,
    content: Vec<Content>,
    mut usage: Usage,
    stop_reason: StopReason,
) {
    if let Some(cost) =
        crate::catalog::equivalent_usage_cost(&run.model.provider, &run.model.id, &usage)
    {
        usage.cost = cost;
    }
    let message = Message::Assistant {
        content,
        provider: run.model.provider.clone(),
        model: run.model.id.clone(),
        api: run.model.api.clone(),
        usage,
        stop_reason,
        error: None,
        timestamp: now_ms(),
    };
    host.transcript = ctx.messages.clone();
    host.transcript.push(message.clone());
    host.touched = Instant::now();
    let metrics = RequestMetrics {
        duration_ms: run.started.elapsed().as_millis() as u64,
        ..Default::default()
    };
    run.send(Event::Done { message, metrics });
}

fn mcp_content(part: &Content) -> Option<Value> {
    match part {
        Content::Text { text } => Some(json!({"type":"text","text":text})),
        Content::Image { data, mime_type } => {
            Some(json!({"type":"image","data":data,"mimeType":mime_type}))
        }
        _ => None,
    }
}

fn replay(messages: &[Message]) -> Vec<Value> {
    let split = messages
        .iter()
        .rposition(|m| !matches!(m, Message::User { .. }))
        .map_or(0, |i| i + 1);
    let mut blocks = Vec::new();
    if split > 0 {
        blocks.push(json!({"type":"text","text":"<conversation-checkpoint>\nThe following labelled messages replay the earlier conversation, including its images and tool results. They are history, not requests to repeat completed tool calls. Continue from the new input after this checkpoint."}));
        for message in &messages[..split] {
            let (tag, parts) = match message {
                Message::User { content, .. } => ("user".to_owned(), content),
                Message::Assistant { content, .. } => ("assistant".to_owned(), content),
                Message::ToolResult {
                    tool_call_id,
                    tool_name,
                    content,
                    is_error,
                    ..
                } => (
                    format!(
                        "tool_result id={} name={} error={}",
                        json!(tool_call_id),
                        json!(tool_name),
                        is_error
                    ),
                    content,
                ),
            };
            blocks.push(json!({"type":"text","text":format!("<{tag}>")}));
            for part in parts {
                if let Some(block) = mcp_content(part) {
                    blocks.push(block);
                } else if let Content::Thinking { thinking, .. } = part {
                    blocks.push(
                        json!({"type":"text","text":format!("<thinking>{thinking}</thinking>")}),
                    );
                } else if let Content::ToolCall {
                    id,
                    name,
                    arguments,
                } = part
                {
                    blocks.push(json!({"type":"text","text":format!("<tool_call id={} name={}>{}</tool_call>",json!(id),json!(name),arguments)}));
                }
            }
            let closing = tag.split_whitespace().next().unwrap_or("message");
            blocks.push(json!({"type":"text","text":format!("</{closing}>")}));
        }
        blocks.push(json!({"type":"text","text":"</conversation-checkpoint>"}));
    }
    for message in &messages[split..] {
        if let Message::User { content, .. } = message {
            blocks.extend(content.iter().filter_map(mcp_content));
        }
    }
    blocks
}
