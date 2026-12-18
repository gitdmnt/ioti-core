//! OWNER: Core. Summarize-and-rollover when the live context grows past the threshold.
//!
//! Runs right after a turn, while the provider cache for (prefix + history) is still warm: the summary
//! request is the turn's last request plus its reply and one instruction. It reuses the exact same system
//! blocks, tools and history, and the turn's request options (message cache mark, effort, session id), so
//! it reads the whole conversation from the cache: Anthropic misses the message cache without the mark or
//! when the thinking setting differs, and Codex only hits on the same `prompt_cache_key` (design-skills 9.2).

use ioti_router::{Content, Context, Message, Model, StreamOptions};

use crate::agent::{self, Attribution};
use crate::{Core, now_ms, stats, thread};

const MAX_THRESHOLD: u64 = 100_000;
/// User-facing messages (user text, assistant text) re-appended verbatim after the summary.
const KEEP_MESSAGES: usize = 4;

const SUMMARY_PROMPT: &str = "Context compaction: the conversation above is about to be replaced by your summary. \
Write a dense summary that lets you continue seamlessly. Include the earlier summary (if any) merged with everything since: \
the user's goals and open requests, decisions made, facts learned, work in progress and its exact state (files, commands, ids), \
anything you promised to do, and the names of the skills you read with `skill` (their text leaves with this compaction; \
read one again when you need it). Omit pleasantries. Reply with the summary only.";

/// Added for a conversation with a channel (design-multi-speaker 2.4), where several people talk.
const CHANNEL_SUMMARY: &str = "Several people talk here: keep who said what (their `from` names and `speaker` ids), \
what each of them asked for and what you promised each of them.";

/// min(100k, 60% of the context window).
pub fn threshold(model: &Model) -> u64 {
    match model.context_window {
        0 => MAX_THRESHOLD,
        w => MAX_THRESHOLD.min(w * 6 / 10),
    }
}

/// Tokens of the live context: the larger of chars/4 and the last reported usage (plus what followed it).
/// `antigravity-acp` replies are skipped: agy reports one usage summed over every step of the turn, not
/// the context length.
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
        .rposition(|m| matches!(m, Message::Assistant { usage, api, .. } if api != "antigravity-acp" && usage.input + usage.cache_read + usage.cache_write > 0))
        .map_or(0, |i| {
            let Message::Assistant { usage, .. } = &ctx.messages[i] else { unreachable!() };
            let after: u64 = ctx.messages[i + 1..].iter().map(|m| thread::plain_text(m).len() as u64 / 4).sum();
            usage.input + usage.cache_read + usage.cache_write + usage.output + after
        });
    (chars / 4).max(by_usage)
}

/// Compacts when `ctx` (the context of the turn that just ended) is over the threshold. Returns whether it did.
/// `opts` are the options the turn's requests were sent with.
pub async fn maybe_compact(
    core: &Core,
    thread_id: i64,
    model: &Model,
    ctx: &Context,
    opts: &StreamOptions,
    attribution: &Attribution,
) -> anyhow::Result<bool> {
    if estimate(ctx) <= threshold(model) {
        return Ok(false);
    }
    compact(core, thread_id, model, ctx, opts, attribution, None).await?;
    Ok(true)
}

/// Summarizes `ctx` with its own frozen prefix, writes a `summary` event at a new epoch, re-appends the
/// last few user-facing messages and drops the prefix snapshot (the next request re-renders memory).
/// `opts` are the turn's request options; only the output cap differs, which no provider keys its cache on.
/// `focus`: what the user asked the summary to keep (`/compact <focus>`, omp's custom instructions).
pub async fn compact(
    core: &Core,
    thread_id: i64,
    model: &Model,
    ctx: &Context,
    opts: &StreamOptions,
    attribution: &Attribution,
    focus: Option<&str>,
) -> anyhow::Result<()> {
    let mut req = ctx.clone();
    req.messages.push(Message::User {
        content: vec![Content::Text {
            text: summary_prompt(focus, in_channel(core, thread_id)),
        }],
        timestamp: now_ms(),
    });
    let opts = StreamOptions {
        max_tokens: Some(8_000),
        // The summary prompt must be the last thing the model reads.
        tail_reminder: None,
        ..opts.clone()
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
    let mut summary = thread::visible_text(&reply);
    if summary.trim().is_empty() && !req.tools.is_empty() {
        tracing::warn!("compaction returned no text; retrying without tools");
        req.tools.clear();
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
        summary = thread::visible_text(&reply);
    }
    anyhow::ensure!(
        !summary.trim().is_empty(),
        "compaction produced an empty summary"
    );
    thread::commit_compaction(core, thread_id, summary.trim(), &tail(&ctx.messages))?;
    if let Err(e) = stats::record_memory_op(
        core,
        attribution
            .scope
            .and_then(crate::stats::scope_bot)
            .or_else(|| crate::memory::own_bot(core, &crate::turns::turn_of(thread_id, None))),
        "compaction",
        None,
        1,
    ) {
        tracing::warn!("record_memory_op failed: {e:#}");
    }
    Ok(())
}

fn summary_prompt(focus: Option<&str>, channel: bool) -> String {
    let mut s = SUMMARY_PROMPT.to_string();
    if channel {
        s.push(' ');
        s.push_str(CHANNEL_SUMMARY);
    }
    if let Some(f) = focus.map(str::trim).filter(|f| !f.is_empty()) {
        s.push_str(&format!(
            "\n\nThe user asked for this compaction; keep in particular what bears on: {f}"
        ));
    }
    s
}

/// Whether `thread_id` is a conversation with a channel (`thread::Conversation`).
fn in_channel(core: &Core, thread_id: i64) -> bool {
    crate::thread::has_channel(core, thread_id).unwrap_or(false)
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
    use ioti_router::{CacheTtl, ScriptedLlm};

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::memory;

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

    fn say(core: &std::sync::Arc<Core>, t: i64, text: String) -> anyhow::Result<()> {
        crate::turns::send_user_input(core, t, vec![Content::Text { text }], "human")
    }

    fn is_summary_request(c: &Context) -> bool {
        c.messages
            .last()
            .is_some_and(|m| thread::visible_text(m) == SUMMARY_PROMPT)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prefix_frozen_within_epoch_and_rerendered_after_compaction() {
        let (core, llm, _dir) =
            testutil::core_only((0..10).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let t = testutil::conversation(&core);
        memory::add(
            &core,
            memory::Scope::ALL,
            &memory::NewMemory::new("pinned", "Likes green tea", "user"),
        )
        .unwrap();

        say(&core, t, "hello".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 2).await; // turn + memory pass
        // Memory added mid-epoch must not change the frozen prefix.
        memory::add(
            &core,
            memory::Scope::ALL,
            &memory::NewMemory::new("pinned", "Likes coffee", "user"),
        )
        .unwrap();
        say(&core, t, "again".into()).unwrap();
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
        let (_, live) = thread::load_live(&core, t).unwrap();
        let ctx = Context {
            system: turns[1].system.clone(),
            messages: live,
            tools: turns[1].tools.clone(),
        };
        let attribution = Attribution {
            thread_kind: "bot".into(),
            scope: Some(memory::Scope::ALL),
        };
        let epoch = thread::epoch(&core, t).unwrap();
        compact(
            &core,
            t,
            &testutil::model(200_000),
            &ctx,
            &StreamOptions::default(),
            &attribution,
            None,
        )
        .await
        .unwrap();
        assert_eq!(thread::epoch(&core, t).unwrap(), epoch + 1);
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

        let (summary, live) = thread::load_live(&core, t).unwrap();
        assert_eq!(summary.as_deref(), Some(NOOP));
        let texts: Vec<String> = live.iter().map(thread::visible_text).collect();
        assert_eq!(texts, vec!["hello", NOOP, "again", NOOP]);
        assert!(matches!(live[0], Message::User { .. }));

        let seen_before = llm.seen.lock().unwrap().len();
        say(&core, t, "third".into()).unwrap();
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

    /// The summary request is the turn's last request plus its reply and the instruction, sent with the
    /// turn's options, so it reads the whole conversation from the provider cache (design-skills 9.2 (6)).
    #[tokio::test(flavor = "multi_thread")]
    async fn summary_request_extends_the_turns_last_request() {
        let (core, llm, _dir) = testutil::core_only_as(
            (0..10).map(|_| ScriptedLlm::text(NOOP)).collect(),
            1_000,
            |s| {
                s.effort = Some(ioti_router::Effort::High);
            },
        );
        let t = testutil::conversation(&core);
        // Over the threshold (600 tokens of a 1,000-token window), so the turn ends in a compaction.
        say(&core, t, "word ".repeat(1_000)).unwrap();
        eventually(|| llm.seen.lock().unwrap().iter().any(is_summary_request)).await;

        let seen = llm.seen.lock().unwrap().clone();
        let seen_opts = llm.seen_opts.lock().unwrap().clone();
        let turn = seen.iter().position(|c| !c.tools.is_empty()).unwrap();
        let summary = seen.iter().position(is_summary_request).unwrap();
        let (turn_req, summary_req) = (&seen[turn], &seen[summary]);
        assert_eq!(summary_req.system, turn_req.system);
        assert_eq!(summary_req.tools, turn_req.tools);
        let n = turn_req.messages.len();
        assert_eq!(&summary_req.messages[..n], &turn_req.messages[..]);
        assert_eq!(summary_req.messages.len(), n + 2);
        assert_eq!(thread::visible_text(&summary_req.messages[n]), NOOP); // the turn's reply
        let (turn_opts, summary_opts) = (&seen_opts[turn], &seen_opts[summary]);
        assert_eq!(turn_opts.reasoning, Some(ioti_router::Effort::High));
        assert_eq!(summary_opts.reasoning, turn_opts.reasoning);
        assert_eq!(summary_opts.message_cache, Some(CacheTtl::Short));
        assert_eq!(summary_opts.message_cache, turn_opts.message_cache);
        assert_eq!(
            summary_opts.session_id.as_deref(),
            Some(format!("thread-{}", t).as_str())
        );
        assert_eq!(summary_opts.session_id, turn_opts.session_id);
        assert_eq!(summary_opts.temperature, turn_opts.temperature);
        assert_eq!(summary_opts.max_tokens, Some(8_000));
    }

    #[tokio::test]
    async fn empty_tool_call_retries_without_tools_and_preserves_history_on_failure() {
        for success in [true, false] {
            let (core, llm, _dir) = testutil::core_only(
                vec![
                    ScriptedLlm::tool_call("call", "test", serde_json::json!({})),
                    ScriptedLlm::text(if success { "summary" } else { "  " }),
                ],
                1_000,
            );
            let thread_id = thread::create(&core, None).unwrap();
            let message = Message::User {
                content: vec![Content::Text {
                    text: "original".into(),
                }],
                timestamp: 0,
            };
            thread::append_message(&core, thread_id, &message).unwrap();
            let ctx = Context {
                messages: vec![message],
                tools: vec![ioti_router::ToolDef {
                    name: "test".into(),
                    description: "test".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }],
                ..Default::default()
            };
            let epoch = thread::epoch(&core, thread_id).unwrap();
            let result = compact(
                &core,
                thread_id,
                &testutil::model(1_000),
                &ctx,
                &StreamOptions::default(),
                &Attribution::default(),
                None,
            )
            .await;
            assert_eq!(result.is_ok(), success);
            let seen = llm.seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].tools.len(), 1);
            assert!(seen[1].tools.is_empty());
            assert_eq!(seen[0].messages, seen[1].messages);
            let (summary, live) = thread::load_live(&core, thread_id).unwrap();
            assert_eq!(summary.as_deref(), success.then_some("summary"));
            assert_eq!(thread::visible_text(&live[0]), "original");
            assert_eq!(
                thread::epoch(&core, thread_id).unwrap(),
                epoch + i64::from(success)
            );
        }
    }

    #[tokio::test]
    async fn maybe_compact_respects_threshold() {
        let (core, _llm, _dir) =
            testutil::core_only(vec![ScriptedLlm::text("short summary")], 1_000);
        let thread_id = thread::create(&core, None).unwrap();
        let user = |t: &str| Message::User {
            content: vec![Content::Text { text: t.into() }],
            timestamp: 0,
        };
        let model = testutil::model(1_000);
        let opts = StreamOptions::default();
        let small = Context {
            messages: vec![user("hi")],
            ..Default::default()
        };
        assert!(
            !maybe_compact(
                &core,
                thread_id,
                &model,
                &small,
                &opts,
                &Attribution::default()
            )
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
            maybe_compact(
                &core,
                thread_id,
                &model,
                &big,
                &opts,
                &Attribution::default()
            )
            .await
            .unwrap()
        );
        let (summary, live) = thread::load_live(&core, thread_id).unwrap();
        assert_eq!(summary.as_deref(), Some("short summary"));
        assert_eq!(live.len(), 1);
    }

    /// agy sums usage over a turn's tool steps, so it overstates the context: estimate falls back to chars/4.
    #[tokio::test]
    async fn antigravity_summed_usage_does_not_trigger_compaction() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 1_000_000);
        let thread_id = thread::create(&core, None).unwrap();
        let assistant = |api: &str, input: u64| Message::Assistant {
            content: vec![Content::Text {
                text: "x".repeat(400),
            }],
            provider: "p".into(),
            model: "m".into(),
            api: api.into(),
            usage: ioti_router::Usage {
                input,
                ..Default::default()
            },
            stop_reason: ioti_router::StopReason::Stop,
            error: None,
            timestamp: 0,
        };
        let user = Message::User {
            content: vec![Content::Text {
                text: "y".repeat(4_000),
            }],
            timestamp: 0,
        };
        let agy = Context {
            messages: vec![user.clone(), assistant("antigravity-acp", 250_000)],
            ..Default::default()
        };
        let chars = estimate(&agy);
        assert!(chars < 2_000, "{chars}");
        assert!(
            !maybe_compact(
                &core,
                thread_id,
                &testutil::model(1_000_000),
                &agy,
                &StreamOptions::default(),
                &Attribution::default()
            )
            .await
            .unwrap()
        );
        // Other APIs still count their usage, plus what followed it.
        let mixed = Context {
            messages: vec![
                user,
                assistant("anthropic-messages", 5_000),
                assistant("antigravity-acp", 250_000),
            ],
            ..Default::default()
        };
        assert_eq!(estimate(&mixed), 5_000 + 100);
    }
}
