//! OWNER: Core. Memory recall: each message the user sends is searched in the bot's memory, and the titles
//! of the close matches go after it as a harness note (`kind="recall"`), so the bot sees what it knows without
//! having to think of `memory_search`. Titles only: the bot reads a body with `memory_get` when it matters.
//! A match counts when its relevance reaches `MIN_SCORE`; a message of almost no content words (`作業して`,
//! `OK`) is not searched.
//!
//! The note is stored in the thread like any message and replayed as it was, never rebuilt: the frozen prefix
//! and everything after the message stay byte for byte what the provider cached. Left out are pinned memories,
//! memories the frozen prefix already shows (in full or as an index line) and memories an earlier note of the
//! live conversation already named. System inputs (routines, task reports, letters) get none.
//!
//! In a channel the recall also searches what the bot keeps about the people who talked there, and each speaker's
//! first message of an epoch comes after their card (`speaker_card`, design-multi-speaker 4.5): the pinned
//! memories about them in full and the indexed ones by title.

use std::collections::HashSet;

use ioti_router::{Content, Message};

use crate::memory::{self, Memory, Scope};
use crate::tools::Turn;
use crate::{Core, channel, prefix, slash, stats, thread};

/// Titles per note.
pub const LIMIT: usize = 5;
/// The note's lines together (chars, header not counted); a line that would pass it ends the note.
pub const MAX_CHARS: usize = 400;
/// A longer title is cut (as `memory::derive_title` cuts a derived one).
pub const TITLE_CHARS: usize = 80;
/// Matches taken per scope before the filters.
const CANDIDATES: usize = 50;
/// The relevance (`memory::search_scored`: bm25, sign turned) a memory needs to be named. Set on the last 40
/// messages of two bots (docs/roadmap.md M10): from 6 to 8 were mostly memories sharing a common word or two
/// with a long message (`タスク`, `フォーム`, `判断待ち`), from 8 up mostly the ones about what it asks.
pub const MIN_SCORE: f64 = 8.0;
/// The content words (`memory::content_words`) a message needs, in chars together, to be searched at all:
/// `作業して` (`作業`), `OK`, `続けて` (none) and `両方に渡せよ` (`両方`) fall short. One word of 2 or 3 chars
/// rarely reaches `MIN_SCORE` alone; two of 2 (`小説` and `構想`) already name what the message is about.
pub const MIN_CONTENT_CHARS: usize = 4;

const ATTRS: &str = "kind=\"recall\"";
/// The note's first line: what the lines are and how to read one (the note's tag says the harness put it).
const HEAD: &str = "Memory titles; `memory` action `get` reads one:";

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

/// Searches the memory of the conversation on `thread_id` for `query` (the user's message) and, when something new
/// turns up, stores the note in the thread and appends it to `messages` (the turn's live history). Never fails the
/// turn.
pub fn attach(core: &Core, thread_id: i64, query: &str, messages: &mut Vec<Message>) {
    let r = (|| -> anyhow::Result<Option<Message>> {
        let prefix = prefix::load(core, thread_id, None)?;
        let mut skip = prefix
            .as_ref()
            .and_then(|p| p.section("memory"))
            .map(ids)
            .unwrap_or_default();
        skip.extend(recalled(messages));
        skip.extend(carded(messages));
        let scopes = scopes(core, thread_id)?;
        let found = find_in(core, &scopes, query, &skip)?;
        if found.is_empty() {
            return Ok(None);
        }
        // How many titles went out; `memory::search` has already counted its hits and misses.
        let bot = memory::own_bot(core, &turn_of(thread_id));
        if let Err(e) = stats::record_memory_op(core, bot, "recall", None, found.len() as i64) {
            tracing::warn!("record_memory_op failed: {e:#}");
        }
        let msg = thread::note(ATTRS, &render(&found));
        thread::append_input(core, thread_id, &msg, "note")?;
        Ok(Some(msg))
    })();
    match r {
        Ok(Some(msg)) => messages.push(msg),
        Ok(None) => {}
        Err(e) => tracing::warn!("memory recall for thread {thread_id}: {e:#}"),
    }
}

/// The turn the memory of the conversation on `thread_id` is seen in (which memory a turn sees does not depend on
/// its channel).
fn turn_of(thread_id: i64) -> Turn<'static> {
    Turn {
        thread_id,
        channel: None,
        speakers: &[],
    }
}

/// Where the recall of the conversation on `thread_id` searches (design-multi-speaker 4.5): what its memory tools
/// see but the speakers (`main_scopes`), and in a channel also what is kept about the people who talked there.
fn scopes(core: &Core, thread_id: i64) -> anyhow::Result<Vec<Scope>> {
    let mut s = main_scopes(core, thread_id)?;
    if crate::thread::has_channel(core, thread_id)? {
        for speaker in crate::channel::thread_speakers(core, thread_id)? {
            s.push(channel::speaker_scope(speaker));
        }
    }
    Ok(s)
}

/// The scopes the memory tools of the conversation see but the speakers (in the ioti app: the bot's own, the
/// shared one and those of the projects it leads).
fn main_scopes(core: &Core, thread_id: i64) -> anyhow::Result<Vec<Scope>> {
    Ok(memory::scopes(core, &turn_of(thread_id))?
        .into_iter()
        .filter(|s| s.kind != channel::SPEAKER)
        .collect())
}

/// The memories to name for `query`: those of [`candidates`] with a relevance of `MIN_SCORE` or more, the
/// closest first, at most `LIMIT` lines within `MAX_CHARS`. A message of under `MIN_CONTENT_CHARS` in content
/// words is not searched: none.
pub fn find(
    core: &Core,
    thread_id: i64,
    query: &str,
    skip: &HashSet<i64>,
) -> anyhow::Result<Vec<Memory>> {
    let scopes = main_scopes(core, thread_id)?;
    find_in(core, &scopes, query, skip)
}

/// [`find`] over `scopes`.
fn find_in(
    core: &Core,
    scopes: &[Scope],
    query: &str,
    skip: &HashSet<i64>,
) -> anyhow::Result<Vec<Memory>> {
    let content: usize = memory::content_words(query)
        .iter()
        .map(|w| w.chars().count())
        .sum();
    if content < MIN_CONTENT_CHARS {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut chars = 0;
    for (m, score) in candidates_in(core, scopes, query, skip)? {
        let n = line(&m).chars().count();
        if score < MIN_SCORE || out.len() == LIMIT || chars + n > MAX_CHARS {
            break;
        }
        chars += n;
        out.push(m);
    }
    Ok(out)
}

/// [`candidates_in`] the scopes of `memory_search` in the conversation on `thread_id` but the speakers.
#[cfg(test)]
fn candidates(
    core: &Core,
    thread_id: i64,
    query: &str,
    skip: &HashSet<i64>,
) -> anyhow::Result<Vec<(Memory, f64)>> {
    let scopes = main_scopes(core, thread_id)?;
    candidates_in(core, &scopes, query, skip)
}

/// `memory::search_scored` over `scopes`: indexed and search memories not in `skip`, by relevance, the closest
/// first. The log memory of a consolidation and the memories it merged into another are left out: they repeat
/// what others hold.
fn candidates_in(
    core: &Core,
    scopes: &[Scope],
    query: &str,
    skip: &HashSet<i64>,
) -> anyhow::Result<Vec<(Memory, f64)>> {
    let mut out = Vec::new();
    for scope in scopes {
        for (m, score) in memory::search_scored(core, *scope, query, None, CANDIDATES)? {
            if m.visibility != "pinned"
                && m.source != "consolidation"
                && !m.title.starts_with("merged into #")
                && !skip.contains(&m.id)
            {
                out.push((m, score));
            }
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(out)
}

// ---------- speaker cards ----------

/// Deletes the speaker cards about `speaker` from every thread (the speaker's memories are gone,
/// `channel::SpeakerScope::forget`).
pub fn delete_cards(core: &Core, speaker: i64) -> anyhow::Result<()> {
    let card = card_start(speaker);
    let threads = core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let found: Vec<(i64, i64, String)> = {
            let mut st = tx.prepare(
                "SELECT id, thread_id, body FROM events WHERE origin = 'note' AND kind = 'message'",
            )?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut threads = HashSet::new();
        for (id, thread_id, body) in found {
            let Ok(msg) = serde_json::from_str::<Message>(&body) else {
                continue;
            };
            if thread::visible_text(&msg).starts_with(&card) {
                tx.execute("DELETE FROM events WHERE id = ?1", [id])?;
                threads.insert(thread_id);
            }
        }
        tx.commit()?;
        Ok(threads)
    })?;
    for thread_id in threads {
        core.emit(crate::CoreEvent::ThreadChanged { thread_id });
    }
    Ok(())
}

/// How the card of `speaker` starts: `<harness-note kind="speaker" speaker="s3">`.
pub(crate) fn card_start(speaker: i64) -> String {
    format!(
        "{} kind=\"speaker\" speaker=\"s{speaker}\">",
        thread::NOTE_TAG
    )
}

/// The speakers the cards in `messages` (one epoch's live history) are about.
pub fn card_speakers(messages: &[Message]) -> HashSet<i64> {
    let head = format!("{} kind=\"speaker\" speaker=\"s", thread::NOTE_TAG);
    messages
        .iter()
        .filter(|m| thread::is_note(m))
        .filter_map(|m| {
            let text = thread::visible_text(m);
            let rest = text.strip_prefix(&head)?;
            rest[..rest.find('"')?].parse().ok()
        })
        .collect()
}

/// Ids of the memories the cards in `messages` showed (recall leaves them out, as it does the prefix's).
fn carded(messages: &[Message]) -> HashSet<i64> {
    let head = format!("{} kind=\"speaker\"", thread::NOTE_TAG);
    messages
        .iter()
        .filter(|m| thread::is_note(m))
        .map(thread::visible_text)
        .filter(|t| t.starts_with(&head))
        .flat_map(|t| ids(&t))
        .collect()
}

/// The card of a speaker (design-multi-speaker 4.5): what is kept about them, the pinned memories in full
/// and the indexed ones by title, as a harness note to go right before their first message of the epoch (the
/// frozen prefix cannot take in someone who comes in later). None when it keeps nothing about them.
pub fn speaker_card(core: &Core, speaker: i64) -> anyhow::Result<Option<Message>> {
    let body = memory::render_for_prompt(core, channel::speaker_scope(speaker))?;
    if body.trim().is_empty() {
        return Ok(None);
    }
    let who = memory::speaker_label(core, speaker);
    Ok(Some(thread::note(
        &format!("kind=\"speaker\" speaker=\"s{speaker}\""),
        &format!("What you remember about {who}:\n\n{}", body.trim()),
    )))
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
    use ioti_router::{Context, ScriptedLlm};

    use super::*;
    use crate::agent::testutil::own;
    use crate::agent::testutil::{self, eventually};
    use crate::memory::NewMemory;
    use crate::scopes::{ScopeKind, ScopeRef, Section, Use, Visible};

    const NOOP: &str = r#"{"ops":[]}"#;

    fn setup() -> (
        std::sync::Arc<Core>,
        std::sync::Arc<ScriptedLlm>,
        tempfile::TempDir,
        Bot,
    ) {
        let (core, llm, dir) =
            testutil::core_only((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        testutil::owns(&core);
        let t = testutil::conversation(&core);
        (
            core,
            llm,
            dir,
            Bot {
                id: t,
                thread_id: t,
            },
        )
    }

    /// A conversation of a core-only test with a memory of its own (`testutil::own`): `id` and `thread_id` are its
    /// thread.
    struct Bot {
        id: i64,
        thread_id: i64,
    }

    /// A kind like the ioti app's `project`: every turn sees the memory of project 5, not in the prompt.
    struct Led;

    impl ScopeKind for Led {
        fn name(&self) -> &'static str {
            "project"
        }

        fn visible(&self, _: &Core, _: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>> {
            Ok(match use_ {
                Use::Memory => vec![Visible::new(5, "p")],
                _ => Vec::new(),
            })
        }

        fn section(&self) -> Section {
            Section {
                order: 30,
                heading: "a project",
                prefix: false,
            }
        }
    }

    fn add(core: &Core, scope: Scope, visibility: &str, text: &str) -> i64 {
        memory::add(core, scope, &NewMemory::new(visibility, text, "user")).unwrap()
    }

    /// 1000 memories of no scope, none with the tests' words: bm25 weighs a word by how rare it is in the
    /// whole store, and in a store of a few memories every word is common. Each some 215 chars long, as bm25
    /// also lowers a match in a memory longer than the average (the capped titles' memories are as long).
    fn crowd(core: &Core) {
        core.db
            .with(|c| {
                c.execute(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
                     INSERT INTO memories(scope_kind, scope_id, visibility, text, created_at, updated_at)
                     SELECT 'bot', 0, 'search', 'filler note ' || i || ' ' || ?1, 0, 0 FROM n",
                    ["x".repeat(200)],
                )?;
                Ok(())
            })
            .unwrap();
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
        crate::turns::send_user_input(
            core,
            bot.thread_id,
            vec![ioti_router::Content::Text { text: text.into() }],
            "human",
        )
        .unwrap();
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
        core.scopes.register(std::sync::Arc::new(Led)).unwrap();
        crowd(&core);
        let pinned = add(&core, own(bot.id), "pinned", "fact: zephyr is pinned");
        let indexed = add(&core, own(bot.id), "indexed", "fact: zephyr is indexed");
        let found: Vec<i64> = (0..7)
            .map(|i| add(&core, own(bot.id), "search", &format!("zephyr fact {i}")))
            .collect();
        let unrelated = add(&core, own(bot.id), "search", "kestrel only");
        add(
            &core,
            ScopeRef::new("project", 5),
            "search",
            "quokka in the project",
        );

        say(&core, &llm, &bot, "what about zephyr fact").await;
        let t = turns(&llm);
        let first = t[0].messages.clone();
        // The note comes right after the message; pinned, indexed (in the prefix) and unrelated ones stay out.
        assert_eq!(
            thread::visible_text(&first[first.len() - 2]),
            "what about zephyr fact"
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
        say(&core, &llm, &bot, "zephyr fact again").await;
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
                    "SELECT SUM(n) FROM memory_ops WHERE op = 'recall'",
                    [],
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
        add(&core, own(bot.id), "search", "zephyr fact");
        crate::turns::enqueue(
            &core,
            bot.thread_id,
            "Task #1 zephyr finished".into(),
            None,
            0,
        )
        .unwrap();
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
                    own(bot.id),
                    "search",
                    &format!("zephyr kestrel {i} {long}"),
                )
            })
            .collect();
        crowd(&core);
        let found = find(&core, bot.id, "zephyr kestrel", &HashSet::new()).unwrap();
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
        let rest = find(&core, bot.id, "zephyr kestrel", &skip).unwrap();
        assert_eq!(rest.iter().map(|m| m.id).collect::<Vec<_>>(), vec![ids[5]]);
        add(&core, own(bot.id), "pinned", "quokka wombat pinned");
        assert!(
            find(&core, bot.id, "quokka wombat", &HashSet::new())
                .unwrap()
                .is_empty()
        );
        assert!(
            find(&core, bot.id, "  ", &HashSet::new())
                .unwrap()
                .is_empty()
        );
    }

    /// A memory that shares only a common word with the message stays out, and a message of almost no
    /// content words is not searched at all.
    #[test]
    fn weak_matches_and_wordless_messages_get_nothing() {
        let (core, _llm, _dir, bot) = setup();
        crowd(&core);
        let about = add(&core, own(bot.id), "search", "zephyr kestrel task");
        for i in 0..30 {
            add(&core, own(bot.id), "search", &format!("task {i} done"));
        }
        let searches = || -> i64 {
            core.db
                .with(|c| {
                    Ok(c.query_row(
                        "SELECT COALESCE(SUM(n), 0) FROM memory_ops WHERE op IN ('search_hit', 'search_miss')",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap()
        };
        let found = find(&core, bot.id, "the zephyr kestrel task", &HashSet::new()).unwrap();
        assert_eq!(found.iter().map(|m| m.id).collect::<Vec<_>>(), [about]);
        let all = candidates(
            &core,
            bot.thread_id,
            "the zephyr kestrel task",
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(all.len(), 31, "the task ones match too");
        assert!(
            all.iter()
                .all(|(m, s)| (m.id == about) == (*s >= MIN_SCORE)),
            "{:?}",
            all.iter().map(|(m, s)| (m.id, *s)).collect::<Vec<_>>()
        );

        let before = searches();
        for q in ["作業して", "OK", "続けて", "両方に渡せよ"] {
            assert!(
                find(&core, bot.id, q, &HashSet::new()).unwrap().is_empty(),
                "{q}"
            );
        }
        assert_eq!(searches(), before, "none of them was searched");
        find(&core, bot.id, "kestrel", &HashSet::new()).unwrap();
        assert_eq!(searches(), before + 1);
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
