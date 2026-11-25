//! OWNER: CoreBots. Summarize-and-rollover when the live context grows past the threshold.
//!
//! Runs right after a turn, while the provider cache for (prefix + history) is still warm: the summary
//! request reuses the exact same system blocks, tools and history and only appends an instruction.

use router::{Content, Context, Message, Model, StreamOptions};

use crate::agent::{self, Attribution};
use crate::{Core, now_ms, stats, thread};

const MAX_THRESHOLD: u64 = 100_000;
/// User-facing messages (user text, assistant text) re-appended verbatim after the summary.
const KEEP_MESSAGES: usize = 4;

const SUMMARY_PROMPT: &str = "Context compaction: the conversation above is about to be replaced by your summary. \
Write a dense summary that lets you continue seamlessly. Include the earlier summary (if any) merged with everything since: \
the user's goals and open requests, decisions made, facts learned, work in progress and its exact state (files, commands, ids), \
and anything you promised to do. Omit pleasantries. Reply with the summary only.";

/// min(100k, 60% of the context window).
pub fn threshold(model: &Model) -> u64 {
    match model.context_window {
        0 => MAX_THRESHOLD,
        w => MAX_THRESHOLD.min(w * 6 / 10),
    }
}

/// Tokens of the live context: the larger of chars/4 and the last reported usage (plus what followed it).
pub fn estimate(ctx: &Context) -> u64 {
    let chars: u64 = ctx.system.iter().map(|b| b.text.len() as u64).sum::<u64>()
        + serde_json::to_string(&ctx.tools).map_or(0, |t| t.len() as u64)
        + ctx.messages.iter().map(|m| thread::plain_text(m).len() as u64).sum::<u64>();
    let by_usage = ctx
        .messages
        .iter()
        .rposition(|m| matches!(m, Message::Assistant { usage, .. } if usage.input + usage.cache_read + usage.cache_write > 0))
        .map_or(0, |i| {
            let Message::Assistant { usage, .. } = &ctx.messages[i] else { unreachable!() };
            let after: u64 = ctx.messages[i + 1..].iter().map(|m| thread::plain_text(m).len() as u64 / 4).sum();
            usage.input + usage.cache_read + usage.cache_write + usage.output + after
        });
    (chars / 4).max(by_usage)
}

/// Compacts when `ctx` (the context of the turn that just ended) is over the threshold. Returns whether it did.
pub async fn maybe_compact(core: &Core, thread_id: i64, model: &Model, ctx: &Context, attribution: &Attribution) -> anyhow::Result<bool> {
    if estimate(ctx) <= threshold(model) {
        return Ok(false);
    }
    compact(core, thread_id, model, ctx, attribution).await?;
    Ok(true)
}

/// Summarizes `ctx` with its own frozen prefix, writes a `summary` event at a new epoch, re-appends the
/// last few user-facing messages and drops the prefix snapshot (the next request re-renders memory).
pub async fn compact(core: &Core, thread_id: i64, model: &Model, ctx: &Context, attribution: &Attribution) -> anyhow::Result<()> {
    let mut req = ctx.clone();
    req.messages.push(Message::User { content: vec![Content::Text { text: SUMMARY_PROMPT.into() }], timestamp: now_ms() });
    let opts = StreamOptions { max_tokens: Some(8_000), session_id: Some(format!("thread-{thread_id}")), ..Default::default() };
    let attribution = Attribution { thread_kind: "compaction".into(), ..attribution.clone() };
    let reply = agent::complete(core, core.llm.as_ref(), Some(thread_id), model, &req, &opts, &attribution).await?;
    let summary = thread::visible_text(&reply);
    anyhow::ensure!(!summary.trim().is_empty(), "compaction produced an empty summary");
    thread::commit_compaction(core, thread_id, summary.trim(), &tail(&ctx.messages))?;
    if let Err(e) = stats::record_memory_op(core, attribution.bot_id, "compaction", None, 1) {
        tracing::warn!("record_memory_op failed: {e:#}");
    }
    Ok(())
}

/// The last `KEEP_MESSAGES` user-facing messages, text only, starting with a user message.
fn tail(messages: &[Message]) -> Vec<Message> {
    let mut kept: Vec<Message> = messages
        .iter()
        .filter(|m| !matches!(m, Message::ToolResult { .. }) && !thread::visible_text(m).trim().is_empty())
        .map(|m| {
            let mut m = m.clone();
            if let Message::User { content, .. } | Message::Assistant { content, .. } = &mut m {
                content.retain(|c| matches!(c, Content::Text { .. }));
            }
            m
        })
        .collect();
    kept.drain(..kept.len().saturating_sub(KEEP_MESSAGES));
    while kept.first().is_some_and(|m| !matches!(m, Message::User { .. })) {
        kept.remove(0);
    }
    kept
}
