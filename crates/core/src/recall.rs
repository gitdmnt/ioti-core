//! OWNER: CoreBots. Memory recall: each message the user sends is searched in the bot's memory, and the titles
//! the search finds go after it as a harness note (`kind="recall"`), so the bot sees what it knows without
//! having to think of `memory_search`. Titles only: the bot reads a body with `memory_get` when it matters.
//!
//! The note is stored in the thread like any message and replayed as it was, never rebuilt: the frozen prefix
//! and everything after the message stay byte for byte what the provider cached. Left out are pinned memories,
//! memories the frozen prefix already shows (in full or as an index line) and memories an earlier note of the
//! live conversation already named. System inputs (routines, task reports, letters) get none.

use std::collections::HashSet;

use router::{Content, Message};

use crate::bots::Bot;
use crate::memory::{self, Memory, Scope};
use crate::{Core, prefix, slash, stats, thread};

/// Titles per note.
pub const LIMIT: usize = 5;
/// The note's lines together (chars, header not counted); a line that would pass it ends the note.
pub const MAX_CHARS: usize = 400;
/// A longer title is cut (as `memory::derive_title` cuts a derived one).
pub const TITLE_CHARS: usize = 80;
/// Matches taken per scope before the filters.
const CANDIDATES: usize = 50;

const ATTRS: &str = "kind=\"recall\"";
const HEAD: &str = "Memories found for the message above (titles only; read one with `memory_get` when it matters):";

/// What the user typed in `content`: its texts, a loaded skill (`slash::expand`) and its `/skill:<name>` left out.
pub fn typed(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(match text.rsplit_once(slash::SKILL_CLOSE) {
                Some((_, typed)) => slash::split(typed).map_or(typed.trim(), |(_, rest)| rest),
                None => text.trim(),
            }),
            _ => None,
        })
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Searches the bot's memory for `query` (the user's message) and, when something new turns up, stores the note
/// in the bot's thread and appends it to `messages` (the turn's live history). Never fails the turn.
pub fn attach(core: &Core, bot: &Bot, query: &str, messages: &mut Vec<Message>) {
    let r = (|| -> anyhow::Result<Option<Message>> {
        let prefix = prefix::load(core, bot.thread_id, None)?;
        let mut skip = prefix
            .as_ref()
            .and_then(|p| p.section("memory"))
            .map(ids)
            .unwrap_or_default();
        skip.extend(recalled(messages));
        let found = find(core, bot.id, query, &skip)?;
        if found.is_empty() {
            return Ok(None);
        }
        // How many titles went out; `memory::search` has already counted its hits and misses.
        if let Err(e) =
            stats::record_memory_op(core, Some(bot.id), "recall", None, found.len() as i64)
        {
            tracing::warn!("record_memory_op failed: {e:#}");
        }
        let msg = thread::note(ATTRS, &render(&found));
        thread::append_input(core, bot.thread_id, &msg, "note")?;
        Ok(Some(msg))
    })();
    match r {
        Ok(Some(msg)) => messages.push(msg),
        Ok(None) => {}
        Err(e) => tracing::warn!("memory recall for bot {}: {e:#}", bot.id),
    }
}

/// The memories to name for `query`: `memory::search` over the bot's scope and the projects it leads (the scopes
/// of `memory_search`), indexed and search ones not in `skip`, at most `LIMIT` lines within `MAX_CHARS`. The log
/// memory of a consolidation and the memories it merged into another are left out: they repeat what others hold.
pub fn find(
    core: &Core,
    bot_id: i64,
    query: &str,
    skip: &HashSet<i64>,
) -> anyhow::Result<Vec<Memory>> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut scopes = vec![Scope::Bot(bot_id)];
    scopes.extend(
        memory::led_projects(core, bot_id)?
            .into_iter()
            .map(|(id, _)| Scope::Project(id)),
    );
    let mut seen = skip.clone();
    let mut out = Vec::new();
    let mut chars = 0;
    for scope in scopes {
        for m in memory::search(core, scope, query, None, CANDIDATES)? {
            if m.visibility == "pinned"
                || m.source == "consolidation"
                || m.title.starts_with("merged into #")
                || !seen.insert(m.id)
            {
                continue;
            }
            let n = line(&m).chars().count();
            if out.len() == LIMIT || chars + n > MAX_CHARS {
                return Ok(out);
            }
            chars += n;
            out.push(m);
        }
    }
    Ok(out)
}

/// `- #id YYYY-MM-DD title` (the memory's creation date).
fn line(m: &Memory) -> String {
    let mut title = m.index_title();
    if title.chars().count() > TITLE_CHARS {
        title = format!("{}…", title.chars().take(TITLE_CHARS).collect::<String>());
    }
    let date = chrono::DateTime::from_timestamp_millis(m.created_at)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_default();
    let stale = if m.stale { " [needs review]" } else { "" };
    format!("- #{} {date} {title}{stale}", m.id)
}

/// The note's text (inside the `<harness-note>` tags).
fn render(found: &[Memory]) -> String {
    let lines: Vec<String> = found.iter().map(line).collect();
    format!("{HEAD}\n{}", lines.join("\n"))
}

/// Memory ids of list lines in `text`: `- #12 ...` (an index or recall line) and `- (#12...) ...` (a body).
fn ids(text: &str) -> HashSet<i64> {
    text.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("- ")?;
            let rest = rest.strip_prefix('(').unwrap_or(rest).strip_prefix('#')?;
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest[..end].parse().ok()
        })
        .collect()
}

/// Whether `msg` is a recall note.
fn is_recall(msg: &Message) -> bool {
    thread::is_note(msg)
        && thread::visible_text(msg).starts_with(&format!("{} {ATTRS}>", thread::NOTE_TAG))
}

/// Ids the recall notes in `messages` already named.
fn recalled(messages: &[Message]) -> HashSet<i64> {
    messages
        .iter()
        .filter(|m| is_recall(m))
        .flat_map(|m| ids(&thread::visible_text(m)))
        .collect()
}

#[cfg(test)]
mod tests {
    use router::{Context, ScriptedLlm};

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::bots::{self, BotInput};
    use crate::memory::NewMemory;

    const NOOP: &str = r#"{"ops":[]}"#;

    fn setup() -> (
        std::sync::Arc<Core>,
        std::sync::Arc<ScriptedLlm>,
        tempfile::TempDir,
        Bot,
    ) {
        let (core, llm, dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = bots::create(
            &core,
            &BotInput {
                name: "Ann".into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap();
        (core, llm, dir, bot)
    }

    fn add(core: &Core, scope: Scope, visibility: &str, text: &str) -> i64 {
        memory::add(core, scope, &NewMemory::new(visibility, text, "user")).unwrap()
    }

    /// The bot's turns: the requests that carry tools (the memory passes carry none).
    fn turns(llm: &ScriptedLlm) -> Vec<Context> {
        llm.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| !c.tools.is_empty())
            .cloned()
            .collect()
    }

    /// Sends `text` and waits for its turn and the memory pass after it.
    async fn say(core: &std::sync::Arc<Core>, llm: &ScriptedLlm, bot: &Bot, text: &str) {
        let before = llm.seen.lock().unwrap().len();
        bots::send_user_message(core, bot.id, text.into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= before + 2).await;
    }

    fn note_ids(msg: &Message) -> Vec<i64> {
        assert!(is_recall(msg), "{msg:?}");
        let mut v: Vec<i64> = ids(&thread::visible_text(msg)).into_iter().collect();
        v.sort();
        v
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_users_message_gets_the_titles_its_words_find() {
        let (core, llm, _dir, bot) = setup();
        let pinned = add(&core, Scope::Bot(bot.id), "pinned", "zephyr is pinned");
        let indexed = add(&core, Scope::Bot(bot.id), "indexed", "zephyr is indexed");
        let found: Vec<i64> = (0..7)
            .map(|i| {
                add(
                    &core,
                    Scope::Bot(bot.id),
                    "search",
                    &format!("zephyr fact {i}"),
                )
            })
            .collect();
        let unrelated = add(&core, Scope::Bot(bot.id), "search", "kestrel only");
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO projects(name, path, default_branch, bot_id, created_at) VALUES ('p', '/tmp/p', 'main', ?1, 0)",
                    [bot.id],
                )?;
                Ok(c.last_insert_rowid())
            })
            .map(|pid| add(&core, Scope::Project(pid), "search", "quokka in the project"))
            .unwrap();

        say(&core, &llm, &bot, "what about zephyr").await;
        let t = turns(&llm);
        let first = t[0].messages.clone();
        // The note comes right after the message; pinned, indexed (in the prefix) and unrelated ones stay out.
        assert_eq!(
            thread::visible_text(&first[first.len() - 2]),
            "what about zephyr"
        );
        let named = note_ids(first.last().unwrap());
        assert_eq!(named.len(), LIMIT);
        assert!(named.iter().all(|id| found.contains(id)), "{named:?}");
        for id in [pinned, indexed, unrelated] {
            assert!(!named.contains(&id));
        }
        let prefix: String = t[0].system.iter().map(|b| b.text.as_str()).collect();
        assert!(prefix.contains("zephyr is indexed") || prefix.contains(&format!("#{indexed} ")));
        assert!(
            !prefix.contains("zephyr fact"),
            "the prefix never carries a recall"
        );
        let text = thread::visible_text(first.last().unwrap());
        assert!(
            text.contains(HEAD) && text.contains("zephyr fact"),
            "{text}"
        );

        // The next turn replays the stored note as it was and names only what is new.
        say(&core, &llm, &bot, "zephyr again").await;
        let t = turns(&llm);
        assert_eq!(t[1].system, t[0].system, "the prefix does not change");
        assert_eq!(
            &t[1].messages[..first.len()],
            &first[..],
            "the history replays unchanged"
        );
        let second = note_ids(t[1].messages.last().unwrap());
        assert_eq!(second.len(), found.len() - LIMIT);
        assert!(
            second
                .iter()
                .all(|id| found.contains(id) && !named.contains(id))
        );

        // Nothing new: no note. A project the bot leads is searched too.
        say(&core, &llm, &bot, "zephyr").await;
        let t = turns(&llm);
        assert!(!is_recall(t[2].messages.last().unwrap()));
        say(&core, &llm, &bot, "quokka").await;
        let t = turns(&llm);
        assert!(
            thread::visible_text(t[3].messages.last().unwrap()).contains("quokka in the project")
        );

        let recalled: i64 = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT SUM(n) FROM memory_ops WHERE op = 'recall' AND bot_id = ?1",
                    [bot.id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(recalled, found.len() as i64 + 1);
        let origins: Vec<String> = thread::events(&core, bot.thread_id, None, 100)
            .unwrap()
            .into_iter()
            .filter(
                |r| matches!(&r.item, thread::EventItem::Message { message } if is_recall(message)),
            )
            .filter_map(|r| r.origin)
            .collect();
        assert_eq!(origins, ["note", "note", "note"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn system_input_gets_no_recall() {
        let (core, llm, _dir, bot) = setup();
        add(&core, Scope::Bot(bot.id), "search", "zephyr fact");
        bots::enqueue_system_input(&core, bot.id, "Task #1 zephyr finished".into()).unwrap();
        eventually(|| llm.seen.lock().unwrap().len() >= 2).await;
        let t = turns(&llm);
        assert!(!t[0].messages.iter().any(is_recall));
    }

    #[test]
    fn titles_are_capped_in_count_and_chars() {
        let (core, _llm, _dir, bot) = setup();
        let long = "y".repeat(200);
        let ids: Vec<i64> = (0..6)
            .map(|i| {
                add(
                    &core,
                    Scope::Bot(bot.id),
                    "search",
                    &format!("zephyr {i} {long}"),
                )
            })
            .collect();
        let found = find(&core, bot.id, "zephyr", &HashSet::new()).unwrap();
        let chars: usize = found.iter().map(|m| line(m).chars().count()).sum();
        assert!(chars <= MAX_CHARS, "{chars}");
        assert!(!found.is_empty() && found.len() < LIMIT, "{}", found.len());
        assert!(
            found
                .iter()
                .all(|m| line(m).chars().count() < TITLE_CHARS + 30)
        );
        // `skip` is left out; a pinned memory never comes.
        let skip: HashSet<i64> = ids.iter().copied().take(5).collect();
        let rest = find(&core, bot.id, "zephyr", &skip).unwrap();
        assert_eq!(rest.iter().map(|m| m.id).collect::<Vec<_>>(), vec![ids[5]]);
        add(&core, Scope::Bot(bot.id), "pinned", "quokka pinned");
        assert!(
            find(&core, bot.id, "quokka", &HashSet::new())
                .unwrap()
                .is_empty()
        );
        assert!(
            find(&core, bot.id, "  ", &HashSet::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ids_read_index_body_and_recall_lines() {
        let text = "# Pinned memory\n\n- (#3) body\n- (#14, 2025-01-01) dated\n# Memory index\n\n- #27 title\n- (9 more not shown)\ntext #5";
        let mut v: Vec<i64> = ids(text).into_iter().collect();
        v.sort();
        assert_eq!(v, [3, 14, 27]);
    }

    #[test]
    fn typed_leaves_a_loaded_skill_out() {
        let content = vec![Content::Text {
            text: format!(
                "<skill-invocation name=\"x\">\nlong skill\n{}\n\n/skill:x zephyr",
                slash::SKILL_CLOSE
            ),
        }];
        assert_eq!(typed(&content), "zephyr");
    }
}
