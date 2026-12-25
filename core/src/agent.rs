//! OWNER: Core. The shared agent loop used by bots, sub-agent tasks, compaction and the forget agent.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::future::BoxFuture;
use ioti_router::{
    Content, Context, Event, Llm, Message, Model, RequestMetrics, StopReason, StreamOptions,
    ToolDef, Usage,
};
use rusqlite::params;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{Core, CoreEvent, now_ms, prefix, stats, thread};

/// Tool results larger than this are spilled to `data_dir/tool-outputs/<thread_id>/<call_id>.txt`.
const SPILL_BYTES: usize = 12 * 1024;
/// How much of a spilled result stays inline.
const SPILL_HEAD: usize = 4 * 1024;
/// Consecutive deltas of one content part go to the UI batched, at most this long after the first of the batch
/// (one event per SSE chunk overflowed the core event channel with several bots streaming).
const DELTA_BATCH: Duration = Duration::from_millis(50);

tokio::task_local! {
    /// The peak resident memory reported for the tool call running (`record_peak_rss`).
    static PEAK_RSS: std::cell::Cell<Option<u64>>;
}

/// Reports `bytes` as the peak resident memory of the processes the tool call running started (the largest
/// report wins); the loop keeps it in `tool_calls.peak_rss_bytes`. Outside a call of the loop it does nothing.
pub fn record_peak_rss(bytes: u64) {
    let _ = PEAK_RSS.try_with(|p| p.set(Some(p.get().map_or(bytes, |b| b.max(bytes)))));
}

#[derive(Clone, Debug)]
pub struct ToolCx {
    pub thread_id: i64,
    /// Working directory for file/shell tools (a bot workspace, a project repo, or the data dir).
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    /// This thread's spilled tool outputs, readable by `read`/`grep` besides `cwd`.
    /// `run` always sets it (`data_dir/tool-outputs/<thread_id>`); construct with `None`.
    pub spill_dir: Option<PathBuf>,
    /// The model driving the calling thread (`hosted` web search runs through its provider).
    /// `run` always sets it from `LoopParams::model`; construct with `None`.
    pub model: Option<Model>,
    /// Directories besides `cwd` where `write` and `edit` may write, symlinks resolved the same way
    /// (`tools::resolve`). `turns::run_turn` sets it from `TurnSetup::writable`; construct with none.
    pub writable: Vec<PathBuf>,
}

/// Where oversized tool results of a thread are written.
pub fn spill_dir(core: &Core, thread_id: i64) -> PathBuf {
    core.data_dir
        .join("tool-outputs")
        .join(thread_id.to_string())
}

#[derive(Clone, Debug, Default)]
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![Content::Text { text: text.into() }],
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: vec![Content::Text { text: text.into() }],
            is_error: true,
        }
    }
}

pub trait Tool: Send + Sync {
    fn def(&self) -> ToolDef;
    fn restrict(&self, _allowed: &crate::tools::lists::Allowed) -> Option<Arc<dyn Tool>> {
        None
    }
    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput>;
}

/// Tool definitions sorted by name (providers serialize tools first; order changes bust the cache).
pub fn tool_defs(tools: &[Arc<dyn Tool>]) -> Vec<ToolDef> {
    let mut defs: Vec<ToolDef> = tools.iter().map(|t| t.def()).collect();
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    defs
}

/// Stats attribution for every request the loop makes.
#[derive(Clone, Debug, Default)]
pub struct Attribution {
    /// bot|channel|task|forget|compaction|memory|image|skill (a skill review, `skills_review.rs`): a label core
    /// does not read.
    pub thread_kind: String,
    /// What the request works for (design-crate-split 5.9): the project of a task, the bot of a memory pass or a
    /// conversation. None: the thread's.
    pub scope: Option<crate::scopes::ScopeRef>,
}

pub struct LoopParams {
    pub llm: Arc<dyn Llm>,
    pub model: Model,
    /// Fixed for the whole thread lifetime (never add/remove between turns).
    pub tools: Vec<Arc<dyn Tool>>,
    pub opts: StreamOptions,
    pub max_steps: usize,
    pub tool_cx: ToolCx,
    pub attribution: Attribution,
    /// The concurrency slot of the turn (tasks), given back while a usage limit wait sleeps. None elsewhere.
    pub slot: Option<Arc<crate::slots::TurnSlot>>,
}

/// Streams model turns and executes tool calls until the model stops, `max_steps` is hit, or cancelled.
/// Appends every message to the thread (`thread::append_message`), emits `CoreEvent::Stream`,
/// and records stats (`stats::record_request`, `stats::record_tool`). `ctx.messages` is kept in sync.
///
/// Resumable: tool calls left without results by a crash get an "interrupted" error result (not re-run), then the model continues.
/// While running, `journal` holds a row for the thread; it is removed when `run` returns.
/// Returns `ToolUse` when `max_steps` ran out, `Aborted` on cancel (also when a tool cancels `tool_cx.cancel`).
pub async fn run(
    core: &Core,
    thread_id: i64,
    ctx: &mut Context,
    p: &LoopParams,
) -> anyhow::Result<StopReason> {
    let _running = core.state::<stats::RunningAgents>().enter(thread_id);
    let result = run_steps(core, thread_id, ctx, p).await;
    core.db.with(|c| {
        c.execute("DELETE FROM journal WHERE thread_id = ?1", [thread_id])?;
        Ok(())
    })?;
    result
}

/// Threads with a turn in flight when the app last stopped: (thread_id, journal state).
pub fn journaled(core: &Core) -> anyhow::Result<Vec<(i64, Value)>> {
    core.db.with(|c| {
        let mut stmt = c.prepare("SELECT thread_id, state FROM journal ORDER BY thread_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|r| {
            let (id, state) = r?;
            Ok((id, serde_json::from_str(&state).unwrap_or(Value::Null)))
        })
        .collect()
    })
}

async fn run_steps(
    core: &Core,
    thread_id: i64,
    ctx: &mut Context,
    p: &LoopParams,
) -> anyhow::Result<StopReason> {
    let cancel = &p.tool_cx.cancel;
    let mut opts = p.opts.clone();
    opts.cancel.get_or_insert_with(|| cancel.clone());

    // Calls cut off by a crash or restart are answered with an error, never re-run: they may have had side
    // effects, and a call that restarts the app itself (e.g. `bun run reload rust`) would loop forever.
    for (id, name, _) in unanswered_calls(&ctx.messages) {
        let msg = Message::ToolResult {
            tool_call_id: id,
            tool_name: name,
            content: vec![Content::Text {
                text: "Interrupted: the app stopped or restarted while this call ran, so its outcome is unknown. \
                       It was not re-run. Check the current state before retrying; if this call restarts the app, \
                       the restart has already happened."
                    .into(),
            }],
            is_error: true,
            timestamp: now_ms(),
        };
        thread::append_message(core, thread_id, &msg)?;
        ctx.messages.push(msg);
    }

    // The history's size, for the process samples: before each request and once its answer is in.
    let running = core.state::<stats::RunningAgents>();
    let mut last = StopReason::Stop;
    for step in 0..p.max_steps {
        if cancel.is_cancelled() {
            return Ok(StopReason::Aborted);
        }
        write_journal(core, thread_id, step, p)?;
        running.set_history(thread_id, stats::history_bytes(&ctx.messages));
        let Some((msg, metrics)) = limited_step(core, thread_id, ctx, p, &opts, cancel).await?
        else {
            return Ok(StopReason::Aborted);
        };
        thread::append_message(core, thread_id, &msg)?;
        ctx.messages.push(msg.clone());
        running.set_history(thread_id, stats::history_bytes(&ctx.messages));
        let request_id = record_request(core, thread_id, ctx, p, &msg, &metrics);

        let Message::Assistant {
            content,
            stop_reason,
            ..
        } = &msg
        else {
            unreachable!()
        };
        if matches!(stop_reason, StopReason::Error | StopReason::Aborted) {
            return Ok(*stop_reason);
        }
        let calls = tool_calls(content);
        if calls.is_empty() {
            return Ok(*stop_reason);
        }
        execute_calls(core, thread_id, ctx, p, calls, request_id).await?;
        if cancel.is_cancelled() {
            return Ok(StopReason::Aborted);
        }
        last = *stop_reason;
    }
    Ok(last)
}

/// `stream_step`, but a request refused by a usage limit waits for the reset and is sent again (`limits.rs`)
/// instead of ending the turn. A wait left by the last run (the app stopped while waiting) is served first.
/// The refused requests are recorded in stats, never appended to the thread. None when cancelled while waiting.
/// With `p.slot`, the wait gives the turn's concurrency slot back and takes one again before the request.
async fn limited_step(
    core: &Core,
    thread_id: i64,
    ctx: &Context,
    p: &LoopParams,
    opts: &StreamOptions,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<(Message, RequestMetrics)>> {
    let mut wait = crate::limits::get(core, thread_id)?;
    // The wait has just begun here, not left by the last run or renewed.
    let mut started = false;
    loop {
        if let Some(w) = &wait {
            // The slot goes back for the wait and is taken again (maybe queued) before the request.
            if let Some(slot) = &p.slot {
                slot.release();
            }
            if !crate::limits::sleep(core, w, started, cancel).await? {
                return Ok(None);
            }
            if let Some(slot) = &p.slot
                && !slot.take(cancel).await
            {
                crate::limits::clear(core, thread_id)?;
                return Ok(None);
            }
        }
        let (msg, metrics) = stream_step(core, thread_id, ctx, p, opts, cancel).await;
        let Some(window) = crate::limits::hit(&msg, &metrics) else {
            if wait.is_some() {
                crate::limits::clear(core, thread_id)?;
            }
            return Ok(Some((msg, metrics)));
        };
        record_request(core, thread_id, ctx, p, &msg, &metrics);
        let Message::Assistant { error, .. } = &msg else {
            unreachable!()
        };
        let error = error.as_deref().unwrap_or_default();
        let (w, new) = crate::limits::enter(core, thread_id, window, error)?;
        (wait, started) = (Some(w), new);
    }
}

/// One model request. Always yields an assistant message: failures and cancellation become
/// Error/Aborted messages (tool calls stripped, so call/result pairing never breaks).
async fn stream_step(
    core: &Core,
    thread_id: i64,
    ctx: &Context,
    p: &LoopParams,
    opts: &StreamOptions,
    cancel: &CancellationToken,
) -> (Message, RequestMetrics) {
    let started = Instant::now();
    let mut stream = p.llm.stream(&p.model, ctx, opts);
    let mut partial = String::new();
    let emit = |event| core.emit(CoreEvent::Stream { thread_id, event });
    // The deltas not yet emitted, and when they are due.
    let mut batch: Option<(Event, tokio::time::Instant)> = None;
    let flush = |batch: &mut Option<(Event, tokio::time::Instant)>| {
        if let Some((ev, _)) = batch.take() {
            emit(ev);
        }
    };
    let (mut msg, metrics) = loop {
        let due = batch.as_ref().map(|(_, due)| *due);
        let ev = tokio::select! {
            biased;
            ev = stream.next() => ev,
            _ = cancel.cancelled() => {
                flush(&mut batch);
                let metrics = RequestMetrics { duration_ms: started.elapsed().as_millis() as u64, ..Default::default() };
                let msg = failed(&p.model, StopReason::Aborted, "cancelled", partial);
                emit(Event::Error { message: msg.clone(), metrics: metrics.clone() });
                break (msg, metrics);
            }
            _ = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if due.is_some() => {
                flush(&mut batch);
                continue;
            }
        };
        let Some(ev) = ev else {
            flush(&mut batch);
            let metrics = RequestMetrics {
                duration_ms: started.elapsed().as_millis() as u64,
                ..Default::default()
            };
            let msg = failed(
                &p.model,
                StopReason::Error,
                "stream ended without a terminal event",
                partial,
            );
            emit(Event::Error {
                message: msg.clone(),
                metrics: metrics.clone(),
            });
            break (msg, metrics);
        };
        if let Event::TextDelta { delta, .. } = &ev {
            partial.push_str(delta);
        }
        if is_delta(&ev) {
            let ev = match &mut batch {
                Some((b, _)) => join(b, ev),
                None => Some(ev),
            };
            if let Some(ev) = ev {
                // Another part (or the first delta): what was batched goes out first, in order.
                flush(&mut batch);
                batch = Some((ev, tokio::time::Instant::now() + DELTA_BATCH));
            }
            if batch
                .as_ref()
                .is_some_and(|(_, due)| *due <= tokio::time::Instant::now())
            {
                flush(&mut batch);
            }
            continue;
        }
        // Every other event (a tool call starting or ending, the end of the stream) follows the deltas before it.
        flush(&mut batch);
        let terminal = match &ev {
            Event::Done { message, metrics } | Event::Error { message, metrics } => {
                Some((message.clone(), metrics.clone()))
            }
            _ => None,
        };
        emit(ev);
        if let Some(t) = terminal {
            break t;
        }
    };
    if let Message::Assistant {
        content,
        stop_reason,
        timestamp,
        ..
    } = &mut msg
    {
        if *timestamp == 0 {
            *timestamp = now_ms();
        }
        if matches!(stop_reason, StopReason::Error | StopReason::Aborted) {
            content.retain(|c| !matches!(c, Content::ToolCall { .. }));
        }
    }
    (msg, metrics)
}

fn is_delta(ev: &Event) -> bool {
    matches!(
        ev,
        Event::TextDelta { .. } | Event::ThinkingDelta { .. } | Event::ToolCallDelta { .. }
    )
}

/// Appends `ev` to `batch` when both are deltas of the same kind and part; otherwise gives `ev` back.
fn join(batch: &mut Event, ev: Event) -> Option<Event> {
    match (batch, ev) {
        (Event::TextDelta { index: a, delta: d }, Event::TextDelta { index: b, delta: e })
        | (
            Event::ThinkingDelta { index: a, delta: d },
            Event::ThinkingDelta { index: b, delta: e },
        )
        | (
            Event::ToolCallDelta { index: a, delta: d },
            Event::ToolCallDelta { index: b, delta: e },
        ) if *a == b => {
            d.push_str(&e);
            None
        }
        (_, ev) => Some(ev),
    }
}

fn failed(model: &Model, stop_reason: StopReason, error: &str, partial: String) -> Message {
    let content = if partial.is_empty() {
        vec![]
    } else {
        vec![Content::Text { text: partial }]
    };
    Message::Assistant {
        content,
        provider: model.provider.clone(),
        model: model.id.clone(),
        api: model.api.clone(),
        usage: Usage::default(),
        stop_reason,
        error: Some(error.into()),
        timestamp: now_ms(),
    }
}

fn tool_calls(content: &[Content]) -> Vec<(String, String, Value)> {
    content
        .iter()
        .filter_map(|c| match c {
            Content::ToolCall {
                id,
                name,
                arguments,
            } => Some((id.clone(), name.clone(), arguments.clone())),
            _ => None,
        })
        .collect()
}

/// Tool calls of the last assistant message that have no ToolResult after it.
fn unanswered_calls(messages: &[Message]) -> Vec<(String, String, Value)> {
    let Some(pos) = messages
        .iter()
        .rposition(|m| matches!(m, Message::Assistant { .. }))
    else {
        return vec![];
    };
    let Message::Assistant { content, .. } = &messages[pos] else {
        unreachable!()
    };
    let answered: Vec<&str> = messages[pos + 1..]
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    tool_calls(content)
        .into_iter()
        .filter(|(id, _, _)| !answered.contains(&id.as_str()))
        .collect()
}

async fn execute_calls(
    core: &Core,
    thread_id: i64,
    ctx: &mut Context,
    p: &LoopParams,
    calls: Vec<(String, String, Value)>,
    request_id: Option<i64>,
) -> anyhow::Result<()> {
    let cancel = &p.tool_cx.cancel;
    let tool_cx = ToolCx {
        spill_dir: Some(spill_dir(core, thread_id)),
        model: Some(p.model.clone()),
        ..p.tool_cx.clone()
    };
    for (id, name, args) in calls {
        let started = Instant::now();
        let tool = p.tools.iter().find(|t| t.def().name == name);
        let (out, peak_rss_bytes) = if cancel.is_cancelled() {
            let out =
                ToolOutput::error("Cancelled before this tool ran. Wait for the next instruction.");
            (out, None)
        } else if let Some(tool) = tool {
            core.emit(CoreEvent::ToolStarted {
                thread_id,
                name: name.clone(),
                arguments: args.clone(),
            });
            PEAK_RSS
                .scope(std::cell::Cell::new(None), async {
                    let out = tokio::select! {
                        biased;
                        out = tool.call(args.clone(), &tool_cx) => out,
                        _ = cancel.cancelled() => ToolOutput::error("Cancelled while running. Wait for the next instruction."),
                    };
                    (out, PEAK_RSS.with(std::cell::Cell::get))
                })
                .await
        } else {
            let names: Vec<String> = tool_defs(&p.tools).into_iter().map(|d| d.name).collect();
            let out = ToolOutput::error(format!(
                "Unknown tool `{name}`. Valid tools: {}. Call one of these instead.",
                names.join(", ")
            ));
            (out, None)
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let (content, result_chars, truncated) = spill(core, thread_id, &id, out.content)?;
        let rec = stats::ToolRecord {
            request_id,
            thread_id,
            tool: &name,
            duration_ms,
            is_error: out.is_error,
            args_chars: args.to_string().len(),
            result_chars,
            truncated,
            peak_rss_bytes,
        };
        if let Err(e) = stats::record_tool(core, &rec) {
            tracing::warn!("record_tool failed: {e:#}");
        }
        let msg = Message::ToolResult {
            tool_call_id: id,
            tool_name: name,
            content,
            is_error: out.is_error,
            timestamp: now_ms(),
        };
        thread::append_message(core, thread_id, &msg)?;
        ctx.messages.push(msg);
    }
    Ok(())
}

/// Writes oversized text results to disk and keeps the head inline. Returns (content, total chars, truncated).
fn spill(
    core: &Core,
    thread_id: i64,
    call_id: &str,
    content: Vec<Content>,
) -> anyhow::Result<(Vec<Content>, usize, bool)> {
    let text: String = content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let total = text.chars().count();
    if text.len() <= SPILL_BYTES {
        return Ok((content, total, false));
    }
    let dir = spill_dir(core, thread_id);
    std::fs::create_dir_all(&dir)?;
    let safe_id: String = call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = dir.join(format!("{safe_id}.txt"));
    std::fs::write(&path, &text)?;
    let mut cut = SPILL_HEAD;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut kept = vec![Content::Text {
        text: format!(
            "{}\n\n[Output truncated: {} bytes total, first {cut} shown. Full output saved to {}. \
             Page through it with `read` (line selector, e.g. `<that file>:1-200`) or search it with `grep` (path = that file) instead of re-running.]",
            &text[..cut],
            text.len(),
            path.display()
        ),
    }];
    kept.extend(
        content
            .into_iter()
            .filter(|c| !matches!(c, Content::Text { .. })),
    );
    Ok((kept, total, true))
}

fn write_journal(core: &Core, thread_id: i64, step: usize, p: &LoopParams) -> anyhow::Result<()> {
    let a = &p.attribution;
    let state = json!({
        "step": step,
        "thread_kind": a.thread_kind,
        "scope": a.scope,
    })
    .to_string();
    core.db.with(|c| {
        c.execute(
            "INSERT INTO journal(thread_id, state, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(thread_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at",
            params![thread_id, state, now_ms()],
        )?;
        Ok(())
    })
}

/// Estimated tokens (chars / 4) per context section.
pub fn sections(core: &Core, thread_id: Option<i64>, ctx: &Context) -> BTreeMap<String, u64> {
    let snapshot = thread_id.and_then(|id| prefix::load(core, id, None).ok().flatten());
    let mut s: BTreeMap<String, u64> = [
        "system",
        "tools",
        "skills",
        "memory",
        "history",
        "tool_results",
    ]
    .iter()
    .map(|k| (k.to_string(), 0))
    .collect();
    for block in &ctx.system {
        let h = prefix::hash(&block.text);
        let section = snapshot
            .as_ref()
            .and_then(|p| {
                p.hashes
                    .iter()
                    .find(|(_, v)| **v == h)
                    .map(|(k, _)| k.as_str())
            })
            .unwrap_or("system");
        *s.entry(section.to_string()).or_default() += block.text.len() as u64 / 4;
    }
    *s.get_mut("tools").unwrap() =
        serde_json::to_string(&ctx.tools).map_or(0, |t| t.len() as u64 / 4);
    for m in &ctx.messages {
        let key = if matches!(m, Message::ToolResult { .. }) {
            "tool_results"
        } else {
            "history"
        };
        *s.get_mut(key).unwrap() += thread::plain_text(m).len() as u64 / 4;
    }
    s
}

/// Prefix section hashes for stats: the thread's snapshot plus the tool definitions.
pub fn prefix_hashes(
    core: &Core,
    thread_id: Option<i64>,
    ctx: &Context,
) -> BTreeMap<String, String> {
    let mut h = thread_id
        .and_then(|id| prefix::load(core, id, None).ok().flatten())
        .map(|p| p.hashes)
        .unwrap_or_default();
    if h.is_empty() && !ctx.system.is_empty() {
        let joined: Vec<&str> = ctx.system.iter().map(|b| b.text.as_str()).collect();
        h.insert("system".into(), prefix::hash(&joined.join("\n")));
    }
    h.insert("tools".into(), prefix::tools_hash(&ctx.tools));
    h
}

/// Records one request in stats; failures are logged, never fatal to the turn.
pub fn record_request(
    core: &Core,
    thread_id: i64,
    ctx: &Context,
    p: &LoopParams,
    msg: &Message,
    metrics: &RequestMetrics,
) -> Option<i64> {
    record_request_for(
        core,
        Some(thread_id),
        ctx,
        &p.model,
        &p.attribution,
        msg,
        metrics,
    )
}

/// `record_request` for one-off calls outside the loop (memory pass, compaction, prewarm).
pub fn record_request_for(
    core: &Core,
    thread_id: Option<i64>,
    ctx: &Context,
    model: &Model,
    attribution: &Attribution,
    msg: &Message,
    metrics: &RequestMetrics,
) -> Option<i64> {
    let sections = sections(core, thread_id, ctx);
    let prefix_hashes = prefix_hashes(core, thread_id, ctx);
    let rec = stats::RequestRecord {
        thread_id,
        attribution,
        model,
        message: msg,
        metrics,
        sections: &sections,
        prefix_hashes: &prefix_hashes,
    };
    stats::record_request(core, &rec)
        .inspect_err(|e| tracing::warn!("record_request failed: {e:#}"))
        .ok()
}

/// One request outside the loop: streams to completion (no events forwarded) and records stats.
/// Returns the assistant message; Error/Aborted are returned as `Err` with the provider's error text.
pub async fn complete(
    core: &Core,
    llm: &dyn Llm,
    thread_id: Option<i64>,
    model: &Model,
    ctx: &Context,
    opts: &StreamOptions,
    attribution: &Attribution,
) -> anyhow::Result<Message> {
    let mut stream = llm.stream(model, ctx, opts);
    let mut result = None;
    while let Some(ev) = stream.next().await {
        if let Event::Done { message, metrics } | Event::Error { message, metrics } = ev {
            result = Some((message, metrics));
            break;
        }
    }
    let (msg, metrics) = result.unwrap_or_else(|| {
        (
            failed(
                model,
                StopReason::Error,
                "stream ended without a terminal event",
                String::new(),
            ),
            RequestMetrics::default(),
        )
    });
    record_request_for(core, thread_id, ctx, model, attribution, &msg, &metrics);
    match &msg {
        Message::Assistant {
            stop_reason: StopReason::Error | StopReason::Aborted,
            error,
            ..
        } => {
            anyhow::bail!(
                "{}",
                error.clone().unwrap_or_else(|| "request failed".into())
            )
        }
        _ => Ok(msg),
    }
}

/// What tests build Cores with: core's own tests, and a host's through the `testutil` feature.
#[cfg(any(test, feature = "testutil"))]
pub mod testutil {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ioti_router::{
        Catalog, Content, Context, EventStream, Llm, Model, ModelCost, ScriptedLlm, StreamOptions,
    };

    use crate::Core;

    pub fn model(context_window: u64) -> Model {
        Model {
            provider: "test".into(),
            id: "m".into(),
            name: "Test".into(),
            api: "anthropic-messages".into(),
            base_url: String::new(),
            reasoning: false,
            input: vec!["text".into()],
            cost: ModelCost::default(),
            context_window,
            max_tokens: 4096,
            headers: Default::default(),
            kind: None,
        }
    }

    /// A stand-in for ioti-discord's schema (`ioti_discord::SCHEMA`, the speaker table), which core cannot name: the
    /// ioti app's database has it.
    pub const SPEAKERS: crate::db::Schema = crate::db::Schema {
        name: "discord",
        before: |_| Ok(()),
        sql: &["CREATE TABLE IF NOT EXISTS speakers (id INTEGER PRIMARY KEY, platform TEXT NOT NULL,
                  external_id TEXT NOT NULL, name TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                  last_seen_at INTEGER NOT NULL, UNIQUE (platform, external_id));"],
        added_columns: &[],
        migrate: |_| Ok(()),
    };

    /// A stand-in for ioti-discord's `speaker` kind (`ioti_discord::speakers::SpeakerScope`): the same name,
    /// section and rules, read from the speaker table of `SPEAKERS`.
    pub struct SpeakerTable;

    impl crate::scopes::ScopeKind for SpeakerTable {
        fn name(&self) -> &'static str {
            crate::channel::SPEAKER
        }
        fn visible(
            &self,
            core: &Core,
            turn: &crate::tools::Turn<'_>,
            use_: crate::scopes::Use,
        ) -> anyhow::Result<Vec<crate::scopes::Visible>> {
            let ids = match use_ {
                crate::scopes::Use::Memory => {
                    crate::memory::scope_ids(core, crate::channel::SPEAKER)?
                }
                crate::scopes::Use::Tools => turn.speakers.to_vec(),
                crate::scopes::Use::Skills => return Ok(Vec::new()),
            };
            Ok(ids
                .into_iter()
                .map(|id| crate::scopes::Visible::new(id, crate::memory::speaker_label(core, id)))
                .collect())
        }
        fn section(&self) -> crate::scopes::Section {
            crate::scopes::Section {
                order: 40,
                heading: "what you keep about one person, shown when they speak (id: the number of their `speaker=\"s3\"`)",
                prefix: false,
            }
        }
        fn forget(&self, core: &Core, id: i64) -> anyhow::Result<()> {
            crate::recall::delete_cards(core, id)
        }
        fn writable(
            &self,
            core: &Core,
            _: &crate::tools::Turn<'_>,
            id: i64,
        ) -> anyhow::Result<bool> {
            Ok(self.label(core, id).is_some())
        }
        fn offered(&self, _: &Core, turn: &crate::tools::Turn<'_>) -> anyhow::Result<bool> {
            Ok(turn.channel.is_some())
        }
        fn label(&self, core: &Core, id: i64) -> Option<String> {
            use rusqlite::OptionalExtension as _;
            core.db
                .with(|c| {
                    Ok(
                        c.query_row("SELECT name FROM speakers WHERE id = ?1", [id], |r| {
                            r.get(0)
                        })
                        .optional()?,
                    )
                })
                .ok()
                .flatten()
        }
    }

    /// A Core with core's schema only and nothing of a host registered (`Core::open_in_memory`), on a
    /// `ScriptedLlm` of `turns` and a catalog of `model(context_window)`; its conversations run with `turn_setup`.
    pub fn core_only(
        turns: Vec<Vec<Content>>,
        context_window: u64,
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        core_only_as(turns, context_window, |_| {})
    }

    /// `core_only` with `turn_setup` changed by `change`.
    pub fn core_only_as(
        turns: Vec<Vec<Content>>,
        context_window: u64,
        change: impl FnOnce(&mut crate::TurnSetup),
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let llm = Arc::new(ScriptedLlm::new(turns));
        let catalog = Arc::new(Catalog::from_models(vec![model(context_window)]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm.clone(), catalog).unwrap();
        let mut setup = turn_setup(dir.path());
        change(&mut setup);
        core.set_setup(Arc::new(Fixed(setup))).unwrap();
        (core, llm, dir)
    }

    /// `core_only` on `llm`, with a catalog of `model(200_000)`.
    pub fn core_only_on(llm: Arc<dyn Llm>) -> (Arc<Core>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Arc::new(Catalog::from_models(vec![model(200_000)]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm, catalog).unwrap();
        core.set_setup(Arc::new(Fixed(turn_setup(dir.path()))))
            .unwrap();
        (core, dir)
    }

    /// What a conversation of a core-only test runs with (design-crate-split 5.6.1: core's tests give a fixed
    /// setup): `Ann` on `test/m`, SOUL.md and the working directory under `dir`.
    pub fn turn_setup(dir: &std::path::Path) -> crate::TurnSetup {
        crate::TurnSetup {
            name: "Ann".into(),
            title: String::new(),
            role_prompt: String::new(),
            model: "test/m".into(),
            effort: None,
            roles: Default::default(),
            soul: dir.join("SOUL.md"),
            cwd: dir.join("work"),
            without: Vec::new(),
            writable: Vec::new(),
        }
    }

    /// Every thread runs with the same setup.
    pub struct Fixed(pub crate::TurnSetup);

    impl crate::Setup for Fixed {
        fn turn(&self, _: &Core, _: i64) -> anyhow::Result<crate::TurnSetup> {
            Ok(self.0.clone())
        }

        /// Every thread, oldest first.
        fn conversations(&self, core: &Core) -> anyhow::Result<Vec<i64>> {
            core.db.with(|c| {
                Ok(c.prepare("SELECT id FROM threads ORDER BY id")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            })
        }

        /// Connection `n`'s main conversation is thread `n`.
        fn main_thread(&self, _: &Core, connection: i64) -> anyhow::Result<i64> {
            Ok(connection)
        }

        /// A channel's conversation is its thread, whatever the connection.
        fn channel_thread(
            &self,
            core: &Core,
            _: i64,
            channel: &crate::thread::Channel,
            initial: &[String],
        ) -> anyhow::Result<i64> {
            crate::thread::ensure_channel(core, channel, initial)
        }

        /// The connection named before the `/` of the channel's address (`<connection>/<channel>`, as Discord's).
        fn connection(&self, core: &Core, thread_id: i64) -> Option<i64> {
            match crate::thread::channel(core, thread_id).ok()? {
                Some(ch) => ch.address.split_once('/')?.0.parse().ok(),
                None => Some(thread_id),
            }
        }
    }

    /// A conversation of a core-only test: a thread of its own, without a channel.
    pub fn conversation(core: &Core) -> i64 {
        crate::thread::create(core, None).unwrap()
    }

    /// Registers a stand-in for the speaker kind of the speaker table (`discord::speakers`), which core's schema
    /// lacks, knowing the speakers `known`, without names: every speaker something is kept about for the memory,
    /// the turn's speakers for its tools.
    pub fn speakers(core: &Core, known: &[i64]) {
        struct Speakers(Vec<i64>);
        impl crate::scopes::ScopeKind for Speakers {
            fn name(&self) -> &'static str {
                crate::channel::SPEAKER
            }
            fn visible(
                &self,
                core: &Core,
                turn: &crate::tools::Turn<'_>,
                use_: crate::scopes::Use,
            ) -> anyhow::Result<Vec<crate::scopes::Visible>> {
                let ids = match use_ {
                    crate::scopes::Use::Memory => {
                        crate::memory::scope_ids(core, crate::channel::SPEAKER)?
                    }
                    crate::scopes::Use::Tools => turn.speakers.to_vec(),
                    crate::scopes::Use::Skills => Vec::new(),
                };
                Ok(ids
                    .into_iter()
                    .map(|id| {
                        crate::scopes::Visible::new(id, crate::memory::speaker_label(core, id))
                    })
                    .collect())
            }
            fn section(&self) -> crate::scopes::Section {
                crate::scopes::Section {
                    order: 40,
                    heading: "what you keep about one person",
                    prefix: false,
                }
            }
            fn writable(
                &self,
                _: &Core,
                _: &crate::tools::Turn<'_>,
                id: i64,
            ) -> anyhow::Result<bool> {
                Ok(self.0.contains(&id))
            }
            fn offered(&self, _: &Core, turn: &crate::tools::Turn<'_>) -> anyhow::Result<bool> {
                Ok(turn.channel.is_some())
            }
            fn forget(&self, core: &Core, id: i64) -> anyhow::Result<()> {
                crate::recall::delete_cards(core, id)
            }
            fn label(&self, _: &Core, id: i64) -> Option<String> {
                self.0.contains(&id).then(String::new)
            }
        }
        core.scopes
            .register(Arc::new(Speakers(known.to_vec())))
            .unwrap();
    }

    /// The kind of `own`.
    pub const OWN: &str = "own";

    /// The own memory of the conversation on `thread_id` once `owns` registered its kind.
    pub fn own(thread_id: i64) -> crate::scopes::ScopeRef {
        crate::scopes::ScopeRef::new(OWN, thread_id)
    }

    /// Registers (once) a stand-in for a host's kind like the ioti app's `bot`: every thread sees one memory of its
    /// own (`own`), in the prompt, before the shared one.
    pub fn owns(core: &Core) {
        struct Own;
        impl crate::scopes::ScopeKind for Own {
            fn name(&self) -> &'static str {
                OWN
            }
            fn visible(
                &self,
                _: &Core,
                turn: &crate::tools::Turn<'_>,
                _: crate::scopes::Use,
            ) -> anyhow::Result<Vec<crate::scopes::Visible>> {
                Ok(vec![crate::scopes::Visible::new(turn.thread_id, "Ann")])
            }
            fn section(&self) -> crate::scopes::Section {
                crate::scopes::Section {
                    order: 10,
                    heading: "your own memory, in all your conversations",
                    prefix: true,
                }
            }
        }
        if core.scopes.get(OWN).is_none() {
            core.scopes.register(Arc::new(Own)).unwrap();
        }
    }

    /// All the registered tools of the thread `thread_id`, without a channel.
    pub fn thread_tools(core: &Arc<Core>, thread_id: i64) -> Vec<Arc<dyn crate::agent::Tool>> {
        let turn = crate::tools::Turn {
            thread_id,
            channel: None,
            speakers: &[],
        };
        core.tools.for_turn(core, &turn, &Default::default())
    }

    /// read, write, edit, bash, grep, glob, web_search, web_fetch from the registry (thread 0).
    pub fn coding_tools(core: &Arc<Core>) -> Vec<Arc<dyn crate::agent::Tool>> {
        let turn = crate::tools::Turn {
            thread_id: 0,
            channel: None,
            speakers: &[],
        };
        [
            "read",
            "write",
            "edit",
            "bash",
            "grep",
            "glob",
            "web_search",
            "web_fetch",
        ]
        .iter()
        .filter_map(|n| core.tools.make(n, core, &turn))
        .collect()
    }

    /// The tools a Discord channel starts with (ioti-discord's `CHANNEL_DEFAULT`), for core's tests.
    pub const CHANNEL_TOOLS: &[&str] = &[
        "memory_add",
        "memory_get",
        "memory_remove",
        "memory_search",
        "memory_update",
        "skill",
        "web_fetch",
        "web_search",
    ];

    /// `CHANNEL_TOOLS` as `thread::ensure_channel` takes it.
    pub fn channel_tools() -> Vec<String> {
        CHANNEL_TOOLS.iter().map(|s| s.to_string()).collect()
    }

    /// `#general` on Discord at `address`.
    pub fn discord_channel(address: &str) -> crate::thread::Channel {
        crate::thread::Channel {
            platform: "discord".into(),
            address: address.into(),
            label: "#general".into(),
        }
    }

    /// A conversation of a core-only test in Discord channel `address` with the tools a Discord channel starts with.
    pub fn channel_thread(core: &Core, address: &str) -> i64 {
        crate::thread::ensure_channel(core, &discord_channel(address), &channel_tools()).unwrap()
    }

    /// Stand-ins for the ioti app's `bot` and `project` kinds (`scopes::BOT`, `scopes::PROJECT`), which core's tests
    /// cannot name, with the same names, sections and skill directories: a bot owns its threads (`bot`, `task`), a
    /// project is a repository checkout with the switch of its repository skills (`project`) whose tasks are threads
    /// of a bot in it (`task` with a project).
    #[derive(Default)]
    pub struct App {
        /// thread -> (bot, project of the task)
        threads: std::sync::Mutex<std::collections::BTreeMap<i64, (i64, Option<i64>)>>,
        bots: std::sync::Mutex<Vec<i64>>,
        /// id -> (main checkout, the worktree of each task thread)
        projects: std::sync::Mutex<std::collections::BTreeMap<i64, AppProject>>,
    }

    struct AppProject {
        path: std::path::PathBuf,
        trees: std::collections::BTreeMap<i64, std::path::PathBuf>,
    }

    /// A bot of `App`: its id and its default conversation's thread.
    #[derive(Clone, Copy, Debug)]
    pub struct AppBot {
        pub id: i64,
        pub thread_id: i64,
    }

    /// Registers `App`'s kinds on `core` (a Core of `core_only` or `Core::open_in_memory`) and returns it.
    pub fn app(core: &Core) -> Arc<App> {
        let app = Arc::new(App::default());
        core.scopes
            .register(Arc::new(AppBots(app.clone())))
            .unwrap();
        core.scopes
            .register(Arc::new(AppProjects(app.clone())))
            .unwrap();
        app
    }

    impl App {
        /// A new bot, numbered from 1, with a thread of its own.
        pub fn bot(&self, core: &Core) -> AppBot {
            let mut bots = self.bots.lock().unwrap();
            let id = bots.len() as i64 + 1;
            bots.push(id);
            let thread_id = crate::thread::create(core, None).unwrap();
            self.threads.lock().unwrap().insert(thread_id, (id, None));
            AppBot { id, thread_id }
        }

        /// Thread `thread_id` is a task of bot `bot`, in `project` if any.
        pub fn task(&self, thread_id: i64, bot: i64, project: Option<i64>) {
            self.threads
                .lock()
                .unwrap()
                .insert(thread_id, (bot, project));
        }

        /// Project `id` with its main checkout at `path`.
        pub fn project(&self, id: i64, path: &std::path::Path) {
            self.projects
                .lock()
                .unwrap()
                .entry(id)
                .or_insert(AppProject {
                    path: path.to_path_buf(),
                    trees: Default::default(),
                });
        }

        /// The task on `thread_id` works in project `id`'s worktree `dir`.
        pub fn worktree(&self, id: i64, thread_id: i64, dir: &std::path::Path) {
            if let Some(p) = self.projects.lock().unwrap().get_mut(&id) {
                p.trees.insert(thread_id, dir.to_path_buf());
            }
            if let Some(t) = self.threads.lock().unwrap().get_mut(&thread_id) {
                t.1 = Some(id);
            }
        }

        fn of_thread(&self, thread_id: i64) -> Option<(i64, Option<i64>)> {
            self.threads.lock().unwrap().get(&thread_id).copied()
        }
    }

    struct AppBots(Arc<App>);

    impl crate::scopes::ScopeKind for AppBots {
        fn name(&self) -> &'static str {
            crate::scopes::BOT
        }
        fn visible(
            &self,
            _: &Core,
            turn: &crate::tools::Turn<'_>,
            _: crate::scopes::Use,
        ) -> anyhow::Result<Vec<crate::scopes::Visible>> {
            Ok(self
                .0
                .of_thread(turn.thread_id)
                .map(|(bot, _)| crate::scopes::Visible::new(bot, ""))
                .into_iter()
                .collect())
        }
        fn section(&self) -> crate::scopes::Section {
            crate::scopes::Section {
                order: 10,
                heading: "your own memory, in all your conversations",
                prefix: true,
            }
        }
        fn skill_roots(&self, core: &Core) -> anyhow::Result<Vec<crate::skills::Root>> {
            Ok(crate::skills::bot_roots(&core.data_dir))
        }
        fn check(&self, _: &Core, id: i64) -> anyhow::Result<()> {
            anyhow::ensure!(
                self.0.bots.lock().unwrap().contains(&id),
                "bot {id} does not exist"
            );
            Ok(())
        }
    }

    struct AppProjects(Arc<App>);

    impl crate::scopes::ScopeKind for AppProjects {
        fn name(&self) -> &'static str {
            crate::scopes::PROJECT
        }
        /// The project of the task whose thread it is (no memory: the projects a bot leads are the app's).
        fn visible(
            &self,
            _: &Core,
            turn: &crate::tools::Turn<'_>,
            use_: crate::scopes::Use,
        ) -> anyhow::Result<Vec<crate::scopes::Visible>> {
            if use_ == crate::scopes::Use::Memory {
                return Ok(Vec::new());
            }
            Ok(self
                .0
                .of_thread(turn.thread_id)
                .and_then(|(_, p)| p)
                .map(|p| crate::scopes::Visible::new(p, ""))
                .into_iter()
                .collect())
        }
        fn section(&self) -> crate::scopes::Section {
            crate::scopes::Section {
                order: 30,
                heading: "a project you lead (id: the project's)",
                prefix: false,
            }
        }
        fn skill_roots(&self, _core: &Core) -> anyhow::Result<Vec<crate::skills::Root>> {
            let projects: Vec<(i64, std::path::PathBuf)> = (self.0.projects.lock().unwrap())
                .iter()
                .map(|(id, p)| (*id, p.path.clone()))
                .collect();
            Ok(crate::skills::project_roots(&projects))
        }
        fn check(&self, _: &Core, id: i64) -> anyhow::Result<()> {
            anyhow::ensure!(
                self.0.projects.lock().unwrap().contains_key(&id),
                "project {id}"
            );
            Ok(())
        }
        fn worktree(
            &self,
            _: &Core,
            thread_id: i64,
        ) -> anyhow::Result<Option<crate::skills::Tree>> {
            let projects = self.0.projects.lock().unwrap();
            Ok(projects
                .iter()
                .find_map(|(id, p)| {
                    Some(crate::skills::Tree {
                        project: *id,
                        repo: p.path.clone(),
                        dir: p.trees.get(&thread_id)?.clone(),
                    })
                })
                .filter(|t| t.dir.join(".git").exists()))
        }
    }

    /// `ScriptedLlm`, except that the first `hang` requests stream nothing until cancelled (not recorded in `seen`).
    pub struct Hanging {
        pub inner: Arc<ScriptedLlm>,
        pub hang: AtomicUsize,
    }

    impl Llm for Hanging {
        fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
            let hung = self
                .hang
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if hung {
                Box::pin(futures::stream::pending())
            } else {
                self.inner.stream(model, ctx, opts)
            }
        }
    }

    /// `core_only`'s Core without a setup, but the first `hang` requests hang (see `Hanging`).
    pub fn core_hanging(
        turns: Vec<Vec<Content>>,
        hang: usize,
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let inner = Arc::new(ScriptedLlm::new(turns));
        let llm = Arc::new(Hanging {
            inner: inner.clone(),
            hang: AtomicUsize::new(hang),
        });
        let catalog = Arc::new(Catalog::from_models(vec![model(200_000)]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm, catalog).unwrap();
        (core, inner, dir)
    }

    /// `ScriptedLlm`, except that the first `refuse` requests are refused by a usage limit: HTTP 429 with the
    /// window `test`/`5h` limited until `resets_at` (not recorded in `seen`).
    pub struct Limited {
        pub inner: Arc<ScriptedLlm>,
        pub refuse: AtomicUsize,
        pub resets_at: Option<i64>,
    }

    impl Llm for Limited {
        fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
            let refused = self
                .refuse
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if !refused {
                return self.inner.stream(model, ctx, opts);
            }
            let message = super::failed(
                model,
                ioti_router::StopReason::Error,
                "HTTP 429: usage limit reached (test 5h)",
                String::new(),
            );
            let metrics = ioti_router::RequestMetrics {
                http_status: Some(429),
                quota: vec![ioti_router::quota::QuotaWindow {
                    provider: "test".into(),
                    window: "5h".into(),
                    used_fraction: 1.0,
                    resets_at: self.resets_at,
                    limited: true,
                }],
                ..Default::default()
            };
            Box::pin(futures::stream::iter([
                ioti_router::Event::Start,
                ioti_router::Event::Error { message, metrics },
            ]))
        }
    }

    /// `core_only`'s Core without a setup, but the first `refuse` requests are refused by a usage limit (see
    /// `Limited`).
    pub fn core_limited(
        turns: Vec<Vec<Content>>,
        refuse: usize,
        resets_at: Option<i64>,
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let inner = Arc::new(ScriptedLlm::new(turns));
        let llm = Arc::new(Limited {
            inner: inner.clone(),
            refuse: AtomicUsize::new(refuse),
            resets_at,
        });
        let catalog = Arc::new(Catalog::from_models(vec![model(200_000)]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm, catalog).unwrap();
        (core, inner, dir)
    }

    /// Polls `f` every 20ms for up to 10s.
    pub async fn eventually(mut f: impl FnMut() -> bool) {
        for _ in 0..500 {
            if f() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("condition not reached within 10s");
    }
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;

    fn params(core: &Arc<Core>, thread_id: i64, cwd: PathBuf) -> LoopParams {
        LoopParams {
            llm: core.llm.clone(),
            model: testutil::model(200_000),
            tools: testutil::coding_tools(core),
            opts: StreamOptions::default(),
            max_steps: 10,
            tool_cx: ToolCx {
                thread_id,
                cwd,
                cancel: CancellationToken::new(),
                spill_dir: None,
                model: None,
                writable: Vec::new(),
            },
            attribution: Attribution {
                thread_kind: "task".into(),
                ..Default::default()
            },
            slot: None,
        }
    }

    fn user(text: &str) -> Message {
        Message::User {
            content: vec![Content::Text { text: text.into() }],
            timestamp: now_ms(),
        }
    }

    async fn run_one(core: &Arc<Core>, cwd: PathBuf, prompt: &str) -> (i64, StopReason, Context) {
        let thread_id = thread::create(core, None).unwrap();
        let msg = user(prompt);
        thread::append_message(core, thread_id, &msg).unwrap();
        let p = params(core, thread_id, cwd);
        let mut ctx = Context {
            system: vec![],
            messages: vec![msg],
            tools: tool_defs(&p.tools),
        };
        let stop = run(core, thread_id, &mut ctx, &p).await.unwrap();
        (thread_id, stop, ctx)
    }

    #[tokio::test]
    async fn executes_tool_call_then_stops_and_persists() {
        let (core, llm, dir) = testutil::core_only(
            vec![
                ScriptedLlm::tool_call("c1", "read", json!({"path": "a.txt"})),
                ScriptedLlm::text("done"),
            ],
            200_000,
        );
        let mut events = core.events.subscribe();
        std::fs::write(dir.path().join("a.txt"), "hello file").unwrap();
        let (thread_id, stop, ctx) = run_one(&core, dir.path().to_path_buf(), "read a.txt").await;
        assert_eq!(stop, StopReason::Stop);
        let started: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                CoreEvent::ToolStarted {
                    thread_id,
                    name,
                    arguments,
                } => Some((thread_id, name, arguments)),
                _ => None,
            })
            .collect();
        assert_eq!(
            started,
            [(thread_id, "read".into(), json!({"path": "a.txt"}))]
        );

        let (summary, live) = thread::load_live(&core, thread_id).unwrap();
        assert!(summary.is_none());
        assert_eq!(live, ctx.messages);
        assert_eq!(live.len(), 4);
        assert!(matches!(
            &live[1],
            Message::Assistant {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
        let Message::ToolResult {
            tool_call_id,
            is_error,
            ..
        } = &live[2]
        else {
            panic!("{:?}", live[2])
        };
        assert_eq!((tool_call_id.as_str(), *is_error), ("c1", false));
        assert!(thread::visible_text(&live[2]).contains("hello file"));
        assert_eq!(thread::visible_text(&live[3]), "done");
        // The second request saw the tool result.
        assert_eq!(llm.seen.lock().unwrap()[1].messages.len(), 3);
        // Journal is cleared and events are indexed.
        assert!(journaled(&core).unwrap().is_empty());
        let hits: i64 = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'hello'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(hits, 1);
    }

    #[tokio::test]
    async fn unknown_tool_lists_valid_names() {
        let (core, _llm, dir) = testutil::core_only(
            vec![
                ScriptedLlm::tool_call("c1", "nope", json!({})),
                ScriptedLlm::text("ok"),
            ],
            200_000,
        );
        let mut events = core.events.subscribe();
        let (_, stop, ctx) = run_one(&core, dir.path().to_path_buf(), "x").await;
        assert_eq!(stop, StopReason::Stop);
        let Message::ToolResult { is_error, .. } = &ctx.messages[2] else {
            panic!()
        };
        assert!(is_error);
        let text = thread::visible_text(&ctx.messages[2]);
        assert!(
            text.contains("Unknown tool `nope`")
                && text.contains("bash, edit, glob, grep, read, web_fetch, web_search, write"),
            "{text}"
        );
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, CoreEvent::ToolStarted { .. }))
        );
    }

    #[tokio::test]
    async fn cancelled_call_does_not_emit_tool_started() {
        let (core, _, dir) = testutil::core_only(vec![], 200_000);
        let thread_id = thread::create(&core, None).unwrap();
        let p = params(&core, thread_id, dir.path().to_path_buf());
        p.tool_cx.cancel.cancel();
        let mut events = core.events.subscribe();
        let mut ctx = Context {
            system: vec![],
            messages: vec![],
            tools: vec![],
        };
        execute_calls(
            &core,
            thread_id,
            &mut ctx,
            &p,
            vec![("1".into(), "read".into(), json!({"path": "a"}))],
            None,
        )
        .await
        .unwrap();
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, CoreEvent::ToolStarted { .. }))
        );
    }

    #[tokio::test]
    async fn large_output_is_spilled_and_readable_by_read_and_grep() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let lines: Vec<String> = (1..=3000).map(|i| format!("line {i}")).collect();
        std::fs::write(work.join("big.txt"), lines.join("\n")).unwrap();
        // Fresh DB: the thread is #1.
        let spilled = dir.path().join("tool-outputs").join("1").join("c1.txt");
        let path = spilled.display().to_string();
        let llm = Arc::new(ScriptedLlm::new([
            ScriptedLlm::tool_call("c1", "bash", json!({"command": "cat big.txt"})),
            ScriptedLlm::tool_call("c2", "read", json!({"path": format!("{path}:1500:raw")})),
            ScriptedLlm::tool_call(
                "c3",
                "grep",
                json!({"pattern": "^line 1999$", "path": path}),
            ),
            ScriptedLlm::text("ok"),
        ]));
        let catalog = Arc::new(ioti_router::Catalog::from_models(vec![testutil::model(
            200_000,
        )]));
        let core = Core::open_in_memory(dir.path().to_path_buf(), llm, catalog).unwrap();
        let (thread_id, stop, ctx) = run_one(&core, work, "x").await;
        assert_eq!((thread_id, stop), (1, StopReason::Stop));

        let text = thread::visible_text(&ctx.messages[2]);
        assert!(
            text.contains("[Output truncated") && text.contains(&path),
            "{text}"
        );
        assert!(text.len() < 5 * 1024);
        assert!(std::fs::read_to_string(&spilled).unwrap().len() > 12 * 1024);
        // `read` pages by itself and never spills; the spilled file holds the whole bash output.
        assert_eq!(
            thread::visible_text(&ctx.messages[4]),
            "line 1500",
            "{:?}",
            ctx.messages[4]
        );
        assert!(
            thread::visible_text(&ctx.messages[6]).contains("*1999|line 1999\n"),
            "{:?}",
            ctx.messages[6]
        );
    }

    #[tokio::test]
    async fn interrupted_tool_calls_are_answered_not_rerun() {
        let (core, _llm, dir) = testutil::core_only(vec![ScriptedLlm::text("resumed")], 200_000);
        // `write` would create the file if it were re-run.
        let thread_id = thread::create(&core, None).unwrap();
        let p = params(&core, thread_id, dir.path().to_path_buf());
        let call = Message::Assistant {
            content: ScriptedLlm::tool_call(
                "c9",
                "write",
                json!({"path": "a.txt", "content": "x"}),
            ),
            provider: "test".into(),
            model: "m".into(),
            api: "x".into(),
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error: None,
            timestamp: 1,
        };
        let mut ctx = Context {
            system: vec![],
            messages: vec![user("go"), call],
            tools: tool_defs(&p.tools),
        };
        assert_eq!(
            run(&core, thread_id, &mut ctx, &p).await.unwrap(),
            StopReason::Stop
        );
        assert!(matches!(&ctx.messages[2],
            Message::ToolResult { tool_call_id, is_error: true, .. } if tool_call_id == "c9"));
        assert!(!dir.path().join("a.txt").exists());
        assert_eq!(thread::visible_text(&ctx.messages[3]), "resumed");
    }

    /// How many usage limit waits started (`CoreEvent::LimitWait::started`, what the app notifies once) among the
    /// events `rx` has.
    fn started(rx: &mut crate::events::Receiver) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|ev| matches!(ev, CoreEvent::LimitWait { started: true, .. }))
            .count()
    }

    /// `testutil::core_limited` on core's schema only.
    fn core_limited(
        turns: Vec<Vec<Content>>,
        refuse: usize,
        resets_at: Option<i64>,
    ) -> (Arc<Core>, Arc<ScriptedLlm>, tempfile::TempDir) {
        let inner = Arc::new(ScriptedLlm::new(turns));
        let (core, dir) = testutil::core_only_on(Arc::new(testutil::Limited {
            inner: inner.clone(),
            refuse: std::sync::atomic::AtomicUsize::new(refuse),
            resets_at,
        }));
        (core, inner, dir)
    }

    #[tokio::test]
    async fn usage_limit_waits_for_the_reset_then_sends_again() {
        let reset = now_ms() + 300;
        let (core, llm, dir) = core_limited(vec![ScriptedLlm::text("hi")], 1, Some(reset));
        let mut rx = core.events.subscribe();
        let (thread_id, stop, ctx) = run_one(&core, dir.path().to_path_buf(), "hello").await;
        assert_eq!(stop, StopReason::Stop);
        assert!(now_ms() >= reset);
        // The refused request is not in the thread; the retry is the only request the model saw.
        assert_eq!(ctx.messages.len(), 2);
        assert!(matches!(
            &ctx.messages[1],
            Message::Assistant { error: None, .. }
        ));
        assert_eq!(llm.seen.lock().unwrap().len(), 1);
        assert_eq!(crate::limits::get(&core, thread_id).unwrap(), None);
        // The app notifies from the event that started the wait (`app.rs`).
        let mut waits = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let CoreEvent::LimitWait { until, started, .. } = ev {
                waits.push((until.is_some(), started));
            }
        }
        assert_eq!(waits, [(true, true), (false, false)]);
    }

    #[tokio::test]
    async fn unknown_reset_retries_and_notifies_once() {
        let (core, llm, dir) = core_limited(vec![ScriptedLlm::text("hi")], 3, None);
        let mut rx = core.events.subscribe();
        let (_, stop, _) = run_one(&core, dir.path().to_path_buf(), "hello").await;
        assert_eq!(stop, StopReason::Stop);
        assert_eq!(llm.seen.lock().unwrap().len(), 1);
        assert_eq!(started(&mut rx), 1);
        // The refused requests are in stats.
        let errors: i64 = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM requests WHERE http_status = 429",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(errors, 3);
    }

    #[tokio::test]
    async fn a_wait_left_by_the_last_run_is_served_first() {
        let (core, llm, dir) = testutil::core_only(vec![ScriptedLlm::text("hi")], 200_000);
        let mut rx = core.events.subscribe();
        let thread_id = thread::create(&core, None).unwrap();
        let until = now_ms() + 300;
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO limit_waits(thread_id, provider, window, resets_at, until, since, error)
                     VALUES (?1, 'test', '5h', ?2, ?2, 1, 'refused')",
                    params![thread_id, until],
                )?;
                Ok(())
            })
            .unwrap();
        let msg = user("hello");
        thread::append_message(&core, thread_id, &msg).unwrap();
        let p = params(&core, thread_id, dir.path().to_path_buf());
        let mut ctx = Context {
            system: vec![],
            messages: vec![msg],
            tools: tool_defs(&p.tools),
        };
        let stop = run(&core, thread_id, &mut ctx, &p).await.unwrap();
        assert_eq!(stop, StopReason::Stop);
        assert!(now_ms() >= until);
        assert_eq!(llm.seen.lock().unwrap().len(), 1);
        assert_eq!(crate::limits::get(&core, thread_id).unwrap(), None);
        // Resuming a wait starts none: the app notifies nothing new.
        assert_eq!(started(&mut rx), 0);
    }

    #[tokio::test]
    async fn cancel_while_waiting_ends_the_wait() {
        let (core, _llm, dir) = core_limited(vec![], 1, Some(now_ms() + 3_600_000));
        let thread_id = thread::create(&core, None).unwrap();
        let msg = user("hello");
        thread::append_message(&core, thread_id, &msg).unwrap();
        let p = params(&core, thread_id, dir.path().to_path_buf());
        let cancel = p.tool_cx.cancel.clone();
        let mut ctx = Context {
            system: vec![],
            messages: vec![msg],
            tools: tool_defs(&p.tools),
        };
        let run = {
            let core = core.clone();
            tokio::spawn(async move { run(&core, thread_id, &mut ctx, &p).await.unwrap() })
        };
        testutil::eventually(|| crate::limits::get(&core, thread_id).unwrap().is_some()).await;
        let w = crate::limits::get(&core, thread_id).unwrap().unwrap();
        assert_eq!((w.provider.as_str(), w.window.as_str()), ("test", "5h"));
        assert!(w.until > now_ms() + 3_000_000);
        cancel.cancel();
        assert_eq!(run.await.unwrap(), StopReason::Aborted);
        assert_eq!(crate::limits::get(&core, thread_id).unwrap(), None);
    }

    /// Streams `events`, then nothing until cancelled when `hang`.
    struct Deltas {
        events: Vec<Event>,
        hang: bool,
    }

    impl Llm for Deltas {
        fn stream(&self, _: &Model, _: &Context, _: &StreamOptions) -> ioti_router::EventStream {
            let s = futures::stream::iter(self.events.clone());
            if self.hang {
                Box::pin(s.chain(futures::stream::pending()))
            } else {
                Box::pin(s)
            }
        }
    }

    fn text(index: usize, delta: &str) -> Event {
        Event::TextDelta {
            index,
            delta: delta.into(),
        }
    }

    /// The stream events of `rx` so far, as `kind index text`.
    fn streamed(rx: &mut crate::events::Receiver) -> Vec<String> {
        let mut out = vec![];
        while let Ok(e) = rx.try_recv() {
            let CoreEvent::Stream { event, .. } = e else {
                continue;
            };
            out.push(match event {
                Event::Start => "start".into(),
                Event::TextDelta { index, delta } => format!("text {index} {delta}"),
                Event::ThinkingDelta { index, delta } => format!("thinking {index} {delta}"),
                Event::ToolCallStart { index, name, .. } => format!("start {index} {name}"),
                Event::ToolCallDelta { index, delta } => format!("args {index} {delta}"),
                Event::ToolCallEnd { index, .. } => format!("end {index}"),
                Event::Done { .. } => "done".into(),
                Event::Error { .. } => "error".into(),
            });
        }
        out
    }

    #[tokio::test]
    async fn deltas_of_one_part_are_batched_and_flushed_before_other_events() {
        let (core, _, _dir) = testutil::core_only(vec![], 200_000);
        let done = failed(
            &testutil::model(200_000),
            StopReason::Stop,
            "",
            "abc".into(),
        );
        let events = vec![
            Event::Start,
            Event::ThinkingDelta {
                index: 0,
                delta: "x".into(),
            },
            Event::ThinkingDelta {
                index: 0,
                delta: "y".into(),
            },
            text(1, "a"),
            text(1, "b"),
            text(2, "c"),
            Event::ToolCallStart {
                index: 3,
                id: "t".into(),
                name: "read".into(),
            },
            Event::ToolCallDelta {
                index: 3,
                delta: "{\"pa".into(),
            },
            Event::ToolCallDelta {
                index: 3,
                delta: "th\":1}".into(),
            },
            Event::ToolCallEnd {
                index: 3,
                id: "t".into(),
                name: "read".into(),
                arguments: json!({"path": 1}),
            },
            Event::Done {
                message: done,
                metrics: RequestMetrics::default(),
            },
        ];
        let mut p = params(&core, 1, PathBuf::new());
        p.llm = Arc::new(Deltas {
            events,
            hang: false,
        });
        let mut rx = core.events.subscribe();
        stream_step(
            &core,
            1,
            &Context::default(),
            &p,
            &StreamOptions::default(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(
            streamed(&mut rx),
            [
                "start",
                "thinking 0 xy",
                "text 1 ab",
                "text 2 c",
                "start 3 read",
                "args 3 {\"path\":1}",
                "end 3",
                "done"
            ]
        );
    }

    #[tokio::test]
    async fn batched_deltas_go_out_while_the_stream_is_quiet_and_before_a_cancel() {
        let (core, _, _dir) = testutil::core_only(vec![], 200_000);
        let mut p = params(&core, 1, PathBuf::new());
        p.llm = Arc::new(Deltas {
            events: vec![Event::Start, text(0, "a"), text(0, "b")],
            hang: true,
        });
        let mut rx = core.events.subscribe();
        let cancel = CancellationToken::new();
        let step = tokio::spawn({
            let (core, cancel) = (core.clone(), cancel.clone());
            async move {
                stream_step(
                    &core,
                    1,
                    &Context::default(),
                    &p,
                    &StreamOptions::default(),
                    &cancel,
                )
                .await
            }
        });
        tokio::time::sleep(DELTA_BATCH * 4).await;
        assert_eq!(streamed(&mut rx), ["start", "text 0 ab"]);
        cancel.cancel();
        let (msg, _) = step.await.unwrap();
        assert!(matches!(
            msg,
            Message::Assistant {
                stop_reason: StopReason::Aborted,
                ..
            }
        ));
        assert_eq!(streamed(&mut rx), ["error"]);

        // A delta still batched when the request is cancelled is not lost.
        let mut p = params(&core, 1, PathBuf::new());
        p.llm = Arc::new(Deltas {
            events: vec![Event::Start, text(0, "c")],
            hang: true,
        });
        let cancel = CancellationToken::new();
        let step = tokio::spawn({
            let (core, cancel) = (core.clone(), cancel.clone());
            async move {
                stream_step(
                    &core,
                    1,
                    &Context::default(),
                    &p,
                    &StreamOptions::default(),
                    &cancel,
                )
                .await
            }
        });
        tokio::time::sleep(DELTA_BATCH / 5).await;
        cancel.cancel();
        step.await.unwrap();
        assert_eq!(streamed(&mut rx), ["start", "text 0 c", "error"]);
    }

    /// `tool_calls.peak_rss_bytes` of the calls of a loop that runs `commands` with bash, in order.
    async fn bash_peaks(commands: &[&str]) -> Vec<Option<i64>> {
        let mut turns: Vec<Vec<Content>> = commands
            .iter()
            .enumerate()
            .map(|(i, c)| ScriptedLlm::tool_call(&format!("c{i}"), "bash", json!({"command": c})))
            .collect();
        turns.push(ScriptedLlm::text("done"));
        let (core, _, dir) = testutil::core_only(turns, 200_000);
        let (_, stop, _) = run_one(&core, dir.path().to_path_buf(), "run").await;
        assert_eq!(stop, StopReason::Stop);
        stats::tool_runs(&core, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.peak_rss_bytes)
            .collect()
    }

    /// Holds `mb` MiB for `secs` seconds: a string grown once to that length, zero-filled (a string of one repeated
    /// letter is copied and then compressed by macOS, which moves its peak).
    fn hold(mb: u64, secs: f64) -> String {
        format!(
            "perl -e 'my $x; vec($x, {mb} * 1048576 - 1, 8) = 1; select(undef, undef, undef, {secs})'"
        )
    }

    const MB: i64 = 1 << 20;

    #[tokio::test]
    async fn bash_records_the_peak_memory_of_its_processes() {
        // Where the system's memory is not read (Windows), nothing is measured.
        if ioti_platform::process::resident_memory().is_none() {
            return;
        }
        let peaks = bash_peaks(&[
            "true",
            // A descendant bash waits for, gone before the group is first looked at: `wait4`'s peak.
            &format!("{}; true", hold(100, 0.0)),
            // A command that holds its memory a while.
            &hold(100, 1.0),
        ])
        .await;
        let mb: Vec<i64> = peaks.iter().map(|p| p.unwrap() / MB).collect();
        assert!(mb[0] < 50, "{mb:?}");
        assert!((100..150).contains(&mb[1]), "{mb:?}");
        assert!((100..150).contains(&mb[2]), "{mb:?}");
    }

    #[tokio::test]
    async fn tools_without_processes_record_no_peak() {
        let (core, _, dir) = testutil::core_only(
            vec![
                ScriptedLlm::tool_call("c1", "glob", json!({"pattern": "*"})),
                ScriptedLlm::text("done"),
            ],
            200_000,
        );
        run_one(&core, dir.path().to_path_buf(), "list").await;
        let runs = stats::tool_runs(&core, 0).unwrap();
        assert_eq!(
            (runs[0].tool.as_str(), runs[0].peak_rss_bytes),
            ("glob", None)
        );
        let summary = stats::tool_summary(&core, 0).unwrap();
        assert_eq!((summary[0].calls, summary[0].measured), (1, 0));
        assert_eq!(summary[0].max_peak_rss_bytes, None);
    }

    /// Takes a process sample while it runs.
    struct Sample(Arc<Core>);

    impl Tool for Sample {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "sample".into(),
                description: String::new(),
                parameters: json!({"type": "object"}),
            }
        }

        fn call<'a>(&'a self, _: Value, _: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async move {
                stats::record_process_sample(&self.0).unwrap();
                ToolOutput::text("ok")
            })
        }
    }

    #[tokio::test]
    async fn a_process_sample_has_the_loops_running_and_their_history() {
        // Where the app's memory is not read (Windows), no sample is taken.
        if ioti_platform::process::resident_memory().is_none() {
            return;
        }
        let (core, _, dir) = testutil::core_only(
            vec![
                ScriptedLlm::tool_call("c1", "sample", json!({})),
                ScriptedLlm::text("done"),
            ],
            200_000,
        );
        let thread_id = thread::create(&core, None).unwrap();
        let msg = user("take a sample");
        thread::append_message(&core, thread_id, &msg).unwrap();
        let mut p = params(&core, thread_id, dir.path().to_path_buf());
        p.tools = vec![Arc::new(Sample(core.clone()))];
        let mut ctx = Context {
            system: vec![],
            messages: vec![msg],
            tools: tool_defs(&p.tools),
        };
        run(&core, thread_id, &mut ctx, &p).await.unwrap();
        // After the loop, a sample has no agent.
        stats::record_process_sample(&core).unwrap();
        let samples = stats::process_samples(&core, 0).unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().all(|s| s.rss_bytes > 10 * MB));
        let agents = &samples[0].agents;
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].thread_id, thread_id);
        assert_eq!(agents[0].thread_kind.as_deref(), Some("task"));
        // Sampled during the call: the history then was the prompt and the call.
        assert_eq!(
            agents[0].history_bytes as u64,
            stats::history_bytes(&ctx.messages[..2])
        );
        assert!(samples[1].agents.is_empty());
    }
}
