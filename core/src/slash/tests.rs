use std::path::Path;

use ioti_router::{Content, Message, ScriptedLlm};

use super::*;
use crate::agent::testutil::{self, eventually};
use crate::thread;

const NOOP: &str = r#"{"ops":[]}"#;

fn put_skill(root: &Path, name: &str, extra: &str) {
    let d = root.join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join(skills::SKILL_FILE),
        format!("---\nname: {name}\ndescription: Does {name}\n{extra}---\n# {name}\n\nStep one of {name}.\n"),
    )
    .unwrap();
}

/// What a bot's conversations see (no project's).
fn bot_view(bot: i64) -> View {
    View {
        bot: Some(bot),
        project: None,
    }
}

/// A conversation of a core-only test: `id` and `thread_id` are its thread.
struct Conv {
    id: i64,
    thread_id: i64,
}

fn conversation(core: &Core) -> Conv {
    let t = testutil::conversation(core);
    Conv {
        id: t,
        thread_id: t,
    }
}

/// `slash::submit` for the conversation on `t`: a built-in command runs there, anything else goes to it.
async fn submit_in(core: &Arc<Core>, t: i64, text: String) -> anyhow::Result<Option<Done>> {
    if let Some((b, args)) = builtin(&text) {
        return run(core, &CommandCx::owner_in(t), b, args).await.map(Some);
    }
    say(core, t, vec![Content::Text { text }])?;
    Ok(None)
}

fn say(core: &Arc<Core>, t: i64, content: Vec<Content>) -> anyhow::Result<()> {
    crate::turns::send_user_input(core, t, content, "human")
}

fn rows(core: &Core) -> Vec<skills::Skill> {
    core.db.with(|c| skills::list(c)).unwrap()
}

fn texts(m: &Message) -> String {
    thread::plain_text(m)
}

#[test]
fn builtin_commands_by_name_and_subcommand() {
    assert_eq!(builtin("/compact"), Some((Builtin::Compact, "")));
    assert_eq!(
        builtin("  /compact  keep the API work \n"),
        Some((Builtin::Compact, "keep the API work"))
    );
    assert_eq!(builtin("/memory sync"), Some((Builtin::MemorySync, "")));
    assert_eq!(builtin("/memory\tsync "), Some((Builtin::MemorySync, "")));
    assert_eq!(builtin("/memory"), None, "the subcommand is needed");
    assert_eq!(builtin("/memory sync now"), None, "takes no text");
    assert_eq!(builtin("/settings"), Some((Builtin::Settings, "")));
    assert_eq!(builtin("/settings please"), None);
    assert_eq!(builtin("/compactx"), None);
    assert_eq!(builtin("please /compact"), None, "only at the start");
    assert_eq!(builtin("/"), None);
    for b in Builtin::ALL {
        assert_eq!(builtin(&format!("/{}", b.name())), Some((b, "")), "{b:?}");
    }
}

#[test]
fn skills_by_prefix_or_bare_name_and_builtins_win_a_bare_name() {
    let (core, _llm, dir) = testutil::core_only(vec![], 200_000);
    let shared = skills::shared_dir(dir.path());
    put_skill(&shared, "greet", "");
    put_skill(&shared, "compact", "");
    skills::sync(&core).unwrap();
    let all = rows(&core);
    let view = bot_view(1);

    assert_eq!(
        parse(&all, view, "/skill:greet Taro  san", true),
        Some(Command::Skill("greet", "Taro  san"))
    );
    assert_eq!(
        parse(&all, view, "/greet", true),
        Some(Command::Skill("greet", ""))
    );
    // `/skill:` is always a skill, so a missing one fails loudly at `expand` instead of going out as text.
    assert_eq!(
        parse(&all, view, "/skill:nope", true),
        Some(Command::Skill("nope", ""))
    );
    assert_eq!(parse(&all, view, "/skill:", true), None);
    assert_eq!(
        parse(&all, view, "/compact", true),
        Some(Command::Builtin(Builtin::Compact, ""))
    );
    assert_eq!(
        parse(&all, view, "/compact", false),
        Some(Command::Skill("compact", "")),
        "tasks have no built-in commands"
    );
    assert_eq!(
        parse(&all, view, "/usr/bin/ls -l", true),
        None,
        "a path is text"
    );
    assert_eq!(parse(&all, view, "/nope", true), None);
    assert_eq!(parse(&all, view, "hi /greet", true), None);
}

#[test]
fn candidates_are_the_builtins_then_the_skills_the_view_can_call() {
    let (core, _llm, dir) = testutil::core_only(vec![], 200_000);
    let app = testutil::app(&core);
    let bot = app.bot(&core);
    let other = app.bot(&core);
    let shared = skills::shared_dir(dir.path());
    put_skill(&shared, "alpha", "");
    put_skill(&shared, "hidden-one", "hide: true\n");
    put_skill(&shared, "off", "");
    put_skill(&shared, "mine", "");
    put_skill(&skills::bot_dir(dir.path(), bot.id), "mine", "");
    put_skill(&skills::bot_dir(dir.path(), other.id), "theirs", "");
    skills::sync(&core).unwrap();
    let off = rows(&core).into_iter().find(|s| s.name == "off").unwrap();
    skills::set_disabled(&core, off.id, true).unwrap();
    let all = rows(&core);

    let list = entries(&all, bot_view(bot.id), true);
    let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "compact",
            "memory sync",
            "settings",
            "stats",
            "usage",
            "skill:alpha",
            "skill:hidden-one",
            "skill:mine"
        ],
        "switched off, another bot's and the losing `mine` are left out; a hidden skill is callable by name"
    );
    let mine = list.iter().find(|e| e.name == "skill:mine").unwrap();
    assert_eq!(mine.description, "Does mine");
    assert!(mine.takes_args && mine.builtin.is_none());
    let compact = &list[0];
    assert_eq!(compact.builtin, Some(Builtin::Compact));
    assert!(compact.takes_args && !list[1].takes_args);
    assert!(
        entries(&all, bot_view(bot.id), false)
            .iter()
            .all(|e| e.builtin.is_none()),
        "a task's list has the skills only"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_command_puts_the_skill_into_the_turn_before_the_message() {
    let mut script = vec![ScriptedLlm::text("done")];
    script.extend((0..8).map(|_| ScriptedLlm::text(NOOP)));
    let (core, llm, dir) = testutil::core_only(script, 200_000);
    let bot = conversation(&core);
    put_skill(&skills::shared_dir(dir.path()), "greet", "");
    skills::sync(&core).unwrap();

    say(
        &core,
        bot.thread_id,
        vec![Content::Text {
            text: "/skill:greet Taro".into(),
        }],
    )
    .unwrap();
    eventually(|| !llm.seen.lock().unwrap().is_empty()).await;
    let first = llm.seen.lock().unwrap()[0].clone();
    let sent = texts(first.messages.last().unwrap());
    assert!(
        sent.starts_with(
            "<skill-invocation name=\"greet\">\n[IMPORTANT: The user invoked the \"greet\" skill"
        ),
        "{sent}"
    );
    assert!(
        sent.contains("Step one of greet.") && sent.contains("Directory: "),
        "{sent}"
    );
    assert!(
        !sent.contains("description: Does greet"),
        "the frontmatter stays out"
    );
    assert!(
        sent.ends_with("</skill-invocation>\n\n/skill:greet Taro"),
        "the message as typed comes after the skill: {sent}"
    );
    let read = rows(&core).into_iter().find(|s| s.name == "greet").unwrap();
    assert_eq!(read.read_count, 1, "loading it counts as a read");

    // A bare name works too, and Discord's messages go the same way.
    crate::turns::send_user_input(
        &core,
        bot.thread_id,
        vec![Content::Text {
            text: "/greet".into(),
        }],
        "discord",
    )
    .unwrap();
    eventually(|| {
        thread::load_live(&core, bot.thread_id)
            .unwrap()
            .1
            .iter()
            .filter(|m| texts(m).contains("<skill-invocation name=\"greet\">"))
            .count()
            == 2
    })
    .await;
}

#[tokio::test]
async fn an_unknown_or_switched_off_skill_sends_nothing() {
    let (core, _llm, dir) = testutil::core_only(vec![], 200_000);
    let bot = conversation(&core);
    put_skill(&skills::shared_dir(dir.path()), "off", "");
    skills::sync(&core).unwrap();
    let off = rows(&core).into_iter().find(|s| s.name == "off").unwrap();
    skills::set_disabled(&core, off.id, true).unwrap();

    let err = say(
        &core,
        bot.thread_id,
        vec![Content::Text {
            text: "/skill:nope-xyz".into(),
        }],
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("There is no skill `nope-xyz`"),
        "{err:#}"
    );
    let err = say(
        &core,
        bot.thread_id,
        vec![Content::Text {
            text: "/skill:off".into(),
        }],
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("switched off"), "{err:#}");
    // A switched-off skill is not taken for a bare name: the text goes out as it is.
    say(
        &core,
        bot.thread_id,
        vec![Content::Text {
            text: "/off".into(),
        }],
    )
    .unwrap();
    eventually(|| {
        thread::load_live(&core, bot.thread_id)
            .unwrap()
            .1
            .iter()
            .any(|m| texts(m) == "/off")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn compact_now_summarizes_with_the_focus_and_starts_an_epoch() {
    let (core, llm, _dir) =
        testutil::core_only((0..8).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
    let bot = conversation(&core);
    assert_eq!(
        submit_in(&core, bot.thread_id, "/compact".into())
            .await
            .unwrap(),
        Some(Done::NothingToCompact)
    );
    assert!(llm.seen.lock().unwrap().is_empty());

    assert_eq!(
        submit_in(&core, bot.thread_id, "hello".into())
            .await
            .unwrap(),
        None
    );
    eventually(|| llm.seen.lock().unwrap().len() >= 2).await; // turn + memory pass
    let epoch = thread::epoch(&core, bot.thread_id).unwrap();
    assert_eq!(
        submit_in(&core, bot.thread_id, "/compact the API plan".into())
            .await
            .unwrap(),
        Some(Done::Compacted)
    );
    assert_eq!(thread::epoch(&core, bot.thread_id).unwrap(), epoch + 1);
    let seen = llm.seen.lock().unwrap().clone();
    let summary = seen
        .iter()
        .find(|c| {
            c.messages
                .last()
                .is_some_and(|m| texts(m).starts_with("Context compaction:"))
        })
        .expect("a summary request");
    assert!(
        texts(summary.messages.last().unwrap())
            .ends_with("keep in particular what bears on: the API plan"),
        "{:?}",
        summary.messages.last()
    );
    assert!(
        !thread::load_live(&core, bot.thread_id)
            .unwrap()
            .1
            .iter()
            .any(|m| texts(m).contains("/compact")),
        "the command is not part of the conversation"
    );
    assert!(matches!(
        submit_in(&core, bot.thread_id, "/settings".into())
            .await
            .unwrap(),
        Some(Done::Open {
            builtin: Builtin::Settings
        })
    ));
}

#[test]
fn discord_answers_are_worded_in_both_languages() {
    for done in [
        Done::Compacted,
        Done::NothingToCompact,
        Done::Consolidated {
            report: consolidate::Report::default(),
        },
    ] {
        assert!(!done_text(&done, Lang::Ja).is_empty());
        assert!(!done_text(&done, Lang::En).is_empty());
    }
    assert!(
        done_text(
            &Done::Open {
                builtin: Builtin::Usage
            },
            Lang::En
        )
        .contains("/usage")
    );
}

/// In a channel only the owner's message is a command or invokes a skill (design-multi-speaker 5.3): anyone
/// else's `/compact` runs nothing and their `/skill:` stays text. The owner's `/compact` compacts the channel's
/// conversation.
#[tokio::test(flavor = "multi_thread")]
async fn in_a_channel_only_the_owner_runs_commands_and_skills() {
    let (core, llm, dir) = testutil::core_only(vec![], 200_000);
    put_skill(&skills::shared_dir(dir.path()), "quiz", "");
    skills::sync(&core).unwrap();
    let t = testutil::channel_thread(&core, "1/c1");
    let conv = Conv {
        id: t,
        thread_id: t,
    };

    for text in ["/compact", "/memory sync", "/settings"] {
        assert!(
            run_in_channel(
                &core,
                &CommandCx {
                    owner: false,
                    ..CommandCx::owner_in(conv.thread_id)
                },
                text
            )
            .await
            .is_none(),
            "{text}"
        );
    }
    assert_eq!(
        expand_in_channel(&core, conv.thread_id, false, "/skill:quiz now").unwrap(),
        "/skill:quiz now"
    );
    assert_eq!(
        expand_in_channel(&core, conv.thread_id, false, "/quiz").unwrap(),
        "/quiz"
    );
    assert!(llm.seen.lock().unwrap().is_empty());

    let done = run_in_channel(&core, &CommandCx::owner_in(conv.thread_id), "/compact").await;
    assert_eq!(done.unwrap().unwrap(), Done::NothingToCompact);
    assert!(
        run_in_channel(&core, &CommandCx::owner_in(conv.thread_id), "hello")
            .await
            .is_none()
    );
    let owner = expand_in_channel(&core, conv.thread_id, true, "/skill:quiz now").unwrap();
    assert!(
        owner.starts_with("<skill-invocation name=\"quiz\">") && owner.ends_with("/skill:quiz now"),
        "{owner}"
    );
    // A shared skill shows in a channel too (design-thread-unification 3.4.6: no `own_only`).
    put_skill(&skills::shared_dir(dir.path()), "greet", "");
    skills::sync(&core).unwrap();
    assert!(expand_in_channel(&core, conv.thread_id, true, "/skill:greet").is_ok());
}

/// `/tool` が使えるツールと使えないツールを表示することを固定する。
#[tokio::test(flavor = "multi_thread")]
async fn tool_without_arguments_shows_available_and_unavailable() {
    let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
    testutil::owns(&core);
    let bot = conversation(&core);
    let cx = CommandCx::owner_in(bot.thread_id);
    let here = ScopeRef::new(crate::scopes::THREAD, bot.thread_id);
    let show = async |lang| tool::run(&core, &cx, "", lang).await.unwrap();
    let lines = |s: String| {
        let l: Vec<String> = s.lines().map(String::from).collect();
        assert_eq!(l.len(), 2, "{l:?}");
        l
    };

    let channel = crate::thread::channel(&core, bot.thread_id).unwrap();
    let registered = core
        .tools
        .names(
            &core,
            &crate::turns::turn_of(bot.thread_id, channel.as_ref()),
        )
        .await;
    let registered: std::collections::BTreeSet<_> = registered.into_iter().collect();
    let names = |line: &str| -> std::collections::BTreeSet<String> {
        let value = line.split_once(": ").unwrap().1;
        if value == "none" || value == "なし" {
            return Default::default();
        }
        value
            .split(", ")
            .map(|name| {
                name.strip_prefix('`')
                    .unwrap()
                    .strip_suffix('`')
                    .unwrap()
                    .to_string()
            })
            .collect()
    };
    for allowed in [
        None,
        Some(vec!["read".into(), "web_fetch".into()]),
        Some(vec![]),
    ] {
        crate::tools::lists::set(&core, here, allowed.as_deref()).unwrap();
        let en = lines(show(Lang::En).await);
        let ja = lines(show(Lang::Ja).await);
        assert!(en[0].starts_with("Available tools: "));
        assert!(en[1].starts_with("Unavailable tools: "));
        assert!(ja[0].starts_with("使えるツール: "));
        assert!(ja[1].starts_with("使えないツール: "));
        let available = names(&en[0]);
        let unavailable = names(&en[1]);
        assert_eq!(available, names(&ja[0]));
        assert_eq!(unavailable, names(&ja[1]));
        assert!(available.is_disjoint(&unavailable));
        assert_eq!(
            available
                .union(&unavailable)
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            registered
        );
        match allowed {
            None => {
                assert_eq!(available, registered);
                assert_eq!(en[1], "Unavailable tools: none");
                assert_eq!(ja[1], "使えないツール: なし");
            }
            Some(ref list) if list.is_empty() => {
                assert_eq!(en[0], "Available tools: none");
                assert_eq!(ja[0], "使えるツール: なし");
            }
            Some(_) => {
                assert_eq!(en[0], "Available tools: `read`, `web_fetch`");
                assert_eq!(ja[0], "使えるツール: `read`, `web_fetch`");
                assert!(unavailable.contains("bash"));
            }
        }
    }
}

/// `/tool` (design-crate-split 5.4.4): without a scope it changes the default one (the thread it was typed in);
/// `add` on a scope without a list makes a list of that name, `remove` on one starts from every registered name,
/// removing the last leaves an empty list and only `reset` lifts the limit. Unknown names and kinds are refused
/// with the known ones; nothing reaches the model or the thread.
#[tokio::test(flavor = "multi_thread")]
async fn tool_adds_removes_and_resets_a_scopes_list() {
    let (core, llm, _dir) = testutil::core_only(vec![], 200_000);
    testutil::owns(&core);
    testutil::speakers(&core, &[7]);
    let bot = conversation(&core);
    let cx = CommandCx::owner_in(bot.thread_id);
    let tool = async |args: &str| match run(&core, &cx, Builtin::Tool, args).await.unwrap() {
        Done::Tool { text } => text,
        other => panic!("{other:?}"),
    };
    let list = |scope| crate::tools::lists::get(&core, scope).unwrap();
    let here = ScopeRef::new(crate::scopes::THREAD, bot.thread_id);

    let shown = tool("").await;
    assert!(
        shown.contains("Available tools: ") && shown.contains("`bash`") && !shown.contains("scope"),
        "{shown}"
    );
    let added = tool("add web_fetch").await;
    assert!(
        added.contains("the other tools are no longer allowed"),
        "{added}"
    );
    assert_eq!(list(here), Some(vec!["web_fetch".into()]));
    tool("add read").await;
    assert_eq!(list(here), Some(vec!["read".into(), "web_fetch".into()]));
    let shown = tool("").await;
    assert!(
        shown.starts_with("Available tools: `read`, `web_fetch`\nUnavailable tools: ")
            && shown.contains("`bash`"),
        "{shown}"
    );
    tool("remove read").await;
    let emptied = tool("remove web_fetch").await;
    assert!(emptied.contains("nothing is allowed"), "{emptied}");
    assert_eq!(list(here), Some(vec![]));
    assert!(tool("").await.starts_with("Available tools: none\n"));
    tool("reset").await;
    assert_eq!(list(here), None);

    // `all` as the name: every known tool, or an empty list.
    tool("add read").await;
    let added = tool("add all").await;
    assert!(added.contains("web_fetch"), "{added}");
    let every = list(here).unwrap();
    assert!(every.contains(&"bash".to_string()) && every.contains(&"web_fetch".to_string()));
    assert_eq!(every.iter().filter(|n| *n == "read").count(), 1);
    let emptied = tool("remove all").await;
    assert!(emptied.contains("nothing is allowed"), "{emptied}");
    assert_eq!(list(here), Some(vec![]));
    tool("reset").await;
    assert_eq!(list(here), None);

    // An explicit scope; `all` needs no id and says it applies everywhere.
    let removed = tool("all remove bash").await;
    assert!(removed.contains("every conversation"), "{removed}");
    let all = list(ScopeRef::ALL).unwrap();
    assert!(!all.contains(&"bash".to_string()) && all.contains(&"read".to_string()));

    let shown = tool("").await;
    let in_effect = shown.lines().next().unwrap();
    assert!(
        !in_effect.contains("`bash`") && in_effect.contains("`read`"),
        "{shown}"
    );
    tool(&format!("own {} add read skill", bot.id)).await;
    assert_eq!(
        list(testutil::own(bot.id)),
        Some(vec!["read".into(), "skill".into()])
    );
    assert!(
        tool(&format!("own {}", bot.id))
            .await
            .contains("read, skill")
    );
    assert!(tool("speaker 7").await.contains("no list"));
    tool("all reset").await;
    assert_eq!(list(ScopeRef::ALL), None);

    let unknown = tool("add nope").await;
    assert!(
        unknown.contains("no tool nope") && unknown.contains("web_fetch"),
        "{unknown}"
    );
    let unknown = tool("planet 3 add read").await;
    assert!(
        unknown.contains("no scope kind planet") && unknown.contains("thread"),
        "{unknown}"
    );
    assert!(tool("thread add read").await.starts_with("Usage"));
    assert!(tool("add").await.starts_with("Usage"));
    assert!(tool("reset read").await.starts_with("Usage"));
    assert_eq!(list(here), None);

    // The app's box runs it in the default conversation.
    assert!(matches!(
        submit_in(&core, bot.thread_id, "/tool add read".into())
            .await
            .unwrap(),
        Some(Done::Tool { .. })
    ));
    assert_eq!(list(here), Some(vec!["read".into()]));
    assert!(llm.seen.lock().unwrap().is_empty());
    assert!(
        thread::load_live(&core, bot.thread_id)
            .unwrap()
            .1
            .is_empty()
    );
}

/// In a channel `/tool` is the owner's only and warns that everyone there gets what is added.
#[tokio::test(flavor = "multi_thread")]
async fn tool_in_a_channel_is_the_owners_and_warns() {
    let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
    let t = testutil::channel_thread(&core, "1/c1");
    let conv = Conv {
        id: t,
        thread_id: t,
    };
    let cx = CommandCx::owner_in(conv.thread_id);
    assert!(
        run_in_channel(&core, &CommandCx { owner: false, ..cx }, "/tool add bash")
            .await
            .is_none()
    );
    let Some(Ok(Done::Tool { text })) = run_in_channel(&core, &cx, "/tool add bash").await else {
        panic!()
    };
    assert!(
        text.contains("Everyone who can talk in this channel can now use bash"),
        "{text}"
    );
    assert!(
        thread::tools(&core, conv.thread_id)
            .unwrap()
            .unwrap()
            .contains(&"bash".into())
    );
}
