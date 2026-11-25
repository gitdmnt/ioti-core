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
        + ctx
            .messages
            .iter()
            .map(|m| thread::plain_text(m).len() as u64)
            .sum::<u64>();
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
pub async fn maybe_compact(
    core: &Core,
    thread_id: i64,
    model: &Model,
    ctx: &Context,
    attribution: &Attribution,
) -> anyhow::Result<bool> {
    if estimate(ctx) <= threshold(model) {
        return Ok(false);
    }
    compact(core, thread_id, model, ctx, attribution).await?;
    Ok(true)
}

/// Summarizes `ctx` with its own frozen prefix, writes a `summary` event at a new epoch, re-appends the
/// last few user-facing messages and drops the prefix snapshot (the next request re-renders memory).
pub async fn compact(
    core: &Core,
    thread_id: i64,
    model: &Model,
    ctx: &Context,
    attribution: &Attribution,
) -> anyhow::Result<()> {
    let mut req = ctx.clone();
    req.messages.push(Message::User {
        content: vec![Content::Text {
            text: SUMMARY_PROMPT.into(),
        }],
        timestamp: now_ms(),
    });
    let opts = StreamOptions {
        max_tokens: Some(8_000),
        session_id: Some(format!("thread-{thread_id}")),
        ..Default::default()
    };
    let attribution = Attribution {
        thread_kind: "compaction".into(),
        ..attribution.clone()
    };
    let reply = agent::complete(
        core,
        core.llm.as_ref(),
        Some(thread_id),
        model,
        &req,
        &opts,
        &attribution,
    )
    .await?;
    let summary = thread::visible_text(&reply);
    anyhow::ensure!(
        !summary.trim().is_empty(),
        "compaction produced an empty summary"
    );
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
        .filter(|m| {
            !matches!(m, Message::ToolResult { .. }) && !thread::visible_text(m).trim().is_empty()
        })
        .map(|m| {
            let mut m = m.clone();
            if let Message::User { content, .. } | Message::Assistant { content, .. } = &mut m {
                content.retain(|c| matches!(c, Content::Text { .. }));
            }
            m
        })
        .collect();
    kept.drain(..kept.len().saturating_sub(KEEP_MESSAGES));
    while kept
        .first()
        .is_some_and(|m| !matches!(m, Message::User { .. }))
    {
        kept.remove(0);
    }
    kept
}

#[cfg(test)]
mod tests {
    use router::{CacheTtl, ScriptedLlm};

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::bots::{self, BotInput};
    use crate::memory::{self, Scope};

    const NOOP: &str = r#"{"ops":[]}"#;

    #[test]
    fn threshold_is_min_of_100k_and_60_percent() {
        assert_eq!(threshold(&testutil::model(1_000_000)), 100_000);
        assert_eq!(threshold(&testutil::model(32_000)), 19_200);
        let ctx = Context {
            messages: vec![Message::User {
                content: vec![Content::Text {
                    text: "x".repeat(4_000),
                }],
                timestamp: 0,
            }],
            ..Default::default()
        };
        assert_eq!(estimate(&ctx), 1_000);
    }

    /// Bot turns are the requests that carry tools (memory passes and compaction carry none / come in order).
    fn bot_turns(llm: &ScriptedLlm) -> Vec<Context> {
        llm.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| !c.tools.is_empty() && !is_summary_request(c))
            .cloned()
            .collect()
    }

    fn is_summary_request(c: &Context) -> bool {
        c.messages
            .last()
            .is_some_and(|m| thread::visible_text(m) == SUMMARY_PROMPT)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prefix_frozen_within_epoch_and_rerendered_after_compaction() {
        let (core, llm, _dir) =
            testutil::core((0..10).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = bots::create(
            &core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap();
        memory::add(
            &core,
            Scope::Bot(bot.id),
            &memory::NewMemory::new("pinned", "Likes green tea", "user"),
        )
        .unwrap();

        bots::send_user_message(&core, bot.id, "hello".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 2).await; // turn + memory pass
        // Memory added mid-epoch must not change the frozen prefix.
        memory::add(
            &core,
            Scope::Bot(bot.id),
            &memory::NewMemory::new("pinned", "Likes coffee", "user"),
        )
        .unwrap();
        bots::send_user_message(&core, bot.id, "again".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 4).await;

        let turns = bot_turns(&llm);
        assert_eq!(turns.len(), 2);
        assert_eq!(
            serde_json::to_string(&turns[0].system).unwrap(),
            serde_json::to_string(&turns[1].system).unwrap()
        );
        assert_eq!(turns[0].tools, turns[1].tools);
        assert_eq!(turns[0].system.last().unwrap().cache, Some(CacheTtl::Long));
        let names: Vec<&str> = turns[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.is_sorted(), "{names:?}");
        let joined: String = turns[0].system.iter().map(|b| b.text.as_str()).collect();
        assert!(joined.contains("Likes green tea") && !joined.contains("Likes coffee"));

        // Compact with the live context, as the runtime does after a turn.
        let (_, live) = thread::load_live(&core, bot.thread_id).unwrap();
        let ctx = Context {
            system: turns[1].system.clone(),
            messages: live,
            tools: turns[1].tools.clone(),
        };
        let attribution = Attribution {
            thread_kind: "bot".into(),
            bot_id: Some(bot.id),
            ..Default::default()
        };
        let epoch = thread::epoch(&core, bot.thread_id).unwrap();
        compact(
            &core,
            bot.thread_id,
            &testutil::model(200_000),
            &ctx,
            &attribution,
        )
        .await
        .unwrap();
        assert_eq!(thread::epoch(&core, bot.thread_id).unwrap(), epoch + 1);
        // The summary request reused the frozen prefix + history.
        let summary_req = llm
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|c| is_summary_request(c))
            .cloned()
            .unwrap();
        assert_eq!(summary_req.system, turns[1].system);
        assert_eq!(
            &summary_req.messages[..ctx.messages.len()],
            &ctx.messages[..]
        );

        let (summary, live) = thread::load_live(&core, bot.thread_id).unwrap();
        assert_eq!(summary.as_deref(), Some(NOOP));
        let texts: Vec<String> = live.iter().map(thread::visible_text).collect();
        assert_eq!(texts, vec!["hello", NOOP, "again", NOOP]);
        assert!(matches!(live[0], Message::User { .. }));

        let seen_before = llm.seen.lock().unwrap().len();
        bots::send_user_message(&core, bot.id, "third".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= seen_before + 2).await;
        let turns = bot_turns(&llm);
        assert_eq!(turns.len(), 3);
        assert_ne!(turns[2].system, turns[1].system);
        let joined: String = turns[2].system.iter().map(|b| b.text.as_str()).collect();
        assert!(joined.contains("Likes coffee") && joined.contains("Summary of the conversation"));
        // History after the summary: the re-appended tail plus the new message.
        assert_eq!(thread::visible_text(&turns[2].messages[0]), "hello");
        assert_eq!(
            thread::visible_text(turns[2].messages.last().unwrap()),
            "third"
        );
    }

    #[tokio::test]
    async fn maybe_compact_respects_threshold() {
        let (core, _llm, _dir) = testutil::core(vec![ScriptedLlm::text("short summary")], 1_000);
        let thread_id = thread::create(&core, "worker", None, None).unwrap();
        let user = |t: &str| Message::User {
            content: vec![Content::Text { text: t.into() }],
            timestamp: 0,
        };
        let model = testutil::model(1_000);
        let small = Context {
            messages: vec![user("hi")],
            ..Default::default()
        };
        assert!(
            !maybe_compact(&core, thread_id, &model, &small, &Attribution::default())
                .await
                .unwrap()
        );
        let big = Context {
            messages: vec![user(&"word ".repeat(1_000))],
            ..Default::default()
        };
        for m in &big.messages {
            thread::append_message(&core, thread_id, m).unwrap();
        }
        assert!(
            maybe_compact(&core, thread_id, &model, &big, &Attribution::default())
                .await
                .unwrap()
        );
        let (summary, live) = thread::load_live(&core, thread_id).unwrap();
        assert_eq!(summary.as_deref(), Some("short summary"));
        assert_eq!(live.len(), 1);
    }
}
