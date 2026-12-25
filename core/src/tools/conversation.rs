//! conversation_search: what was said in the conversations of the scopes the turn sees (design-multi-speaker 4.5.1).

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::memory::{ScopeArg, scope_property, turn, when};
use super::parse;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::{Core, memory, thread};

pub const SEARCH: &str = "conversation_search";

/// Chars of a hit's text around the match.
const SNIPPET_CHARS: usize = 240;

pub struct Search {
    pub core: Arc<Core>,
}

#[derive(Deserialize)]
struct SearchArgs {
    query: String,
    scope: Option<ScopeArg>,
    limit: Option<usize>,
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": { "type": "string", "description": "Words to look for in what was said." },
            "scope": scope_property(),
            "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Default 10." }
        },
        "required": ["query"]
    })
}

impl Tool for Search {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: SEARCH.into(),
            description: "Search what was said in the conversations of the scopes you see, this one included \
                (messages and compaction summaries). \
                Returns `(thread 12 #general, time[, summary][, by speaker 3]) text` lines. \
                `scope` is a scope kind and id as memory_search takes it; `thread` with an `id` is one conversation."
                .into(),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: SearchArgs = match parse(SEARCH, args, &schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let limit = a.limit.unwrap_or(10).clamp(1, 50);
            let kind = a.scope.as_ref().map(|s| s.kind.trim());
            let id = a.scope.as_ref().and_then(|s| s.id);
            let hits = thread::readable_threads(&self.core, &turn(cx), kind, id)
                .and_then(|threads| thread::search_threads(&self.core, &threads, &a.query, limit));
            let hits = match hits {
                Ok(h) => h,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Conversation search failed: {e:#}. Retry with simpler words."
                    ));
                }
            };
            if hits.is_empty() {
                return ToolOutput::text(
                    "No conversations match. Try other words or drop the `scope`.",
                );
            }
            let terms: Vec<String> = memory::FullText::new(&a.query)
                .terms()
                .map(String::from)
                .collect();
            ToolOutput::text(
                hits.iter()
                    .map(|h| hit_line(&self.core, h, &terms))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
    }
}

/// `- (thread 12 #general, 2025-01-02 10:00[, summary][, by <speaker>]) …text around the match…`
fn hit_line(core: &Core, h: &thread::Hit, terms: &[String]) -> String {
    let place = h.label.as_deref().filter(|l| !l.is_empty());
    let place = place.map_or(String::new(), |l| format!(" {l}"));
    let kind = if h.summary { ", summary" } else { "" };
    let by = h.speaker.map_or(String::new(), |s| {
        format!(", by {}", memory::speaker_label(core, s))
    });
    format!(
        "- (thread {}{place}, {}{kind}{by}) {}",
        h.thread_id,
        when(Some(h.created_at)),
        snippet(&h.text, terms)
    )
}

/// `SNIPPET_CHARS` of `text` around the first of `terms` it holds (lowercased), on one line.
fn snippet(text: &str, terms: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower: String = text.to_lowercase();
    let at = terms
        .iter()
        .filter_map(|t| lower.find(t.as_str()))
        .min()
        .map_or(0, |b| lower[..b].chars().count());
    let start = at.saturating_sub(SNIPPET_CHARS / 4).min(chars.len());
    let end = (start + SNIPPET_CHARS).min(chars.len());
    let body: String = chars[start..end]
        .iter()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{}{body}{}",
        if start > 0 { "…" } else { "" },
        if end < chars.len() { "…" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil;
    use crate::scopes::ScopeRef;

    fn text(t: &str) -> ioti_router::Message {
        ioti_router::Message::User {
            content: vec![ioti_router::Content::Text { text: t.into() }],
            timestamp: 0,
        }
    }

    fn cx(thread_id: i64) -> ToolCx {
        ToolCx {
            thread_id,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        }
    }

    async fn found(core: &Arc<Core>, thread_id: i64, args: Value) -> String {
        let out = Search { core: core.clone() }
            .call(args, &cx(thread_id))
            .await;
        assert!(!out.is_error, "{out:?}");
        format!("{out:?}")
    }

    async fn find(core: &Arc<Core>, thread_id: i64, query: &str) -> String {
        found(core, thread_id, json!({"query": query})).await
    }

    /// What was said in a thread linked to a scope the turn sees is found from another thread and from the thread
    /// itself, with the thread's scope, name and time; a compaction summary is found too.
    #[tokio::test]
    async fn finds_other_threads_with_their_source() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let main = testutil::conversation(&core);
        let a = testutil::channel_thread(&core, "1/c1");
        thread::link_scope(&core, a, ScopeRef::ALL).unwrap();
        thread::append_input(
            &core,
            a,
            &text("the quarterly zebra budget is approved"),
            "human",
        )
        .unwrap();
        let out = find(&core, main, "zebra").await;
        assert!(out.contains(&format!("thread {a} #general")), "{out}");
        assert!(out.contains("quarterly zebra budget"), "{out}");
        assert!(out.contains(&when(Some(crate::now_ms()))[..10]), "{out}");
        // The thread itself too.
        let out = find(&core, a, "zebra").await;
        assert!(out.contains(&format!("thread {a} #general")), "{out}");
        // A thread no scope links is not searched, even from itself.
        thread::append_input(&core, main, &text("a lonely yak"), "human").unwrap();
        assert!(!find(&core, main, "yak").await.contains("thread "));
        thread::commit_compaction(&core, a, "They agreed on the walrus plan.", &[]).unwrap();
        let out = find(&core, main, "walrus").await;
        assert!(
            out.contains(&format!("thread {a} #general")) && out.contains("summary"),
            "{out}"
        );
    }

    /// A thread no scope links is not searched; `scope` narrows to a kind, an id, or one thread.
    #[tokio::test]
    async fn scope_narrows_the_search() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let main = testutil::conversation(&core);
        let (a, b) = (
            testutil::channel_thread(&core, "1/a"),
            testutil::channel_thread(&core, "1/b"),
        );
        for t in [a, b] {
            thread::append_input(&core, t, &text("a zebra here"), "human").unwrap();
        }
        assert!(!find(&core, main, "zebra").await.contains("thread "));
        thread::link_scope(&core, a, ScopeRef::ALL).unwrap();
        thread::link_scope(&core, b, ScopeRef::ALL).unwrap();
        let out = find(&core, main, "zebra").await;
        assert!(
            out.contains(&format!("thread {a} ")) && out.contains(&format!("thread {b} ")),
            "{out}"
        );
        let one = json!({"query": "zebra", "scope": {"kind": "thread", "id": a}});
        let out = found(&core, main, one).await;
        assert!(
            out.contains(&format!("thread {a} ")) && !out.contains(&format!("thread {b} ")),
            "{out}"
        );
        let all = json!({"query": "zebra", "scope": {"kind": "all", "id": 0}});
        assert!(
            found(&core, main, all)
                .await
                .contains(&format!("thread {b} "))
        );
        // A scope the turn does not see finds nothing.
        let other = json!({"query": "zebra", "scope": {"kind": "bot", "id": 9}});
        assert!(!found(&core, main, other).await.contains("thread "));
    }

    /// Another bot's threads are not searched: a thread is linked to its own bot's scope.
    #[tokio::test]
    async fn leaves_other_bots_threads_out() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let app = testutil::app(&core);
        let (one, two) = (app.bot(&core), app.bot(&core));
        let c = testutil::channel_thread(&core, "1/c1");
        app.task(c, two.id, None);
        thread::link_scope(&core, c, ScopeRef::new(crate::scopes::BOT, two.id)).unwrap();
        thread::append_input(&core, c, &text("the quarterly zebra budget"), "human").unwrap();
        assert!(
            !find(&core, one.thread_id, "zebra")
                .await
                .contains("thread ")
        );
        assert!(
            find(&core, two.thread_id, "zebra")
                .await
                .contains("thread ")
        );
    }

    /// Where someone but the owner talks, only threads of the people who are there are read.
    #[tokio::test]
    async fn keeps_private_threads_from_guests() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let main = testutil::conversation(&core);
        let (x, y, z) = (
            testutil::channel_thread(&core, "1/x"),
            testutil::channel_thread(&core, "1/y"),
            testutil::channel_thread(&core, "1/z"),
        );
        let say = |t, who: Option<i64>, w: &str| {
            thread::link_scope(&core, t, ScopeRef::ALL).unwrap();
            thread::append_input_as(&core, t, &text(&format!("secret {w} talk")), "discord", who)
                .unwrap()
        };
        thread::link_scope(&core, main, ScopeRef::ALL).unwrap();
        thread::append_input(&core, main, &text("secret owner talk"), "human").unwrap();
        say(x, Some(7), "x");
        say(y, Some(8), "y");
        say(z, Some(7), "z");
        let out = find(&core, x, "secret").await;
        assert!(out.contains(&format!("thread {x} ")), "{out}");
        assert!(out.contains(&format!("thread {z} ")), "{out}");
        assert!(!out.contains(&format!("thread {y} ")), "{out}");
        assert!(!out.contains(&format!("thread {main} ")), "{out}");
        // The owner's own conversation reads them all.
        let out = find(&core, main, "secret").await;
        assert!(
            [x, y, z]
                .iter()
                .all(|t| out.contains(&format!("thread {t} "))),
            "{out}"
        );
    }
}
