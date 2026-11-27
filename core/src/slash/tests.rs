use std::path::Path;

use router::{Content, Message, ScriptedLlm};

use super::*;
use crate::agent::testutil::{self, eventually};
use crate::bots::BotInput;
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

fn new_bot(core: &Core) -> bots::Bot {
    bots::create(
        core,
        &BotInput {
            name: "Ann".into(),
            model: "test/m".into(),
            ..Default::default()
        },
    )
    .unwrap()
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
    let (core, _llm, dir) = testutil::core(vec![], 200_000);
    let shared = skills::shared_dir(dir.path());
    put_skill(&shared, "greet", "");
    put_skill(&shared, "compact", "");
    skills::sync(&core).unwrap();
    let all = rows(&core);
    let view = bots::skill_view(1);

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
    let (core, _llm, dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    let other = new_bot(&core);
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

    let list = entries(&all, bots::skill_view(bot.id), true);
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
        entries(&all, bots::skill_view(bot.id), false)
            .iter()
            .all(|e| e.builtin.is_none()),
        "a task's list has the skills only"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_skill_command_puts_the_skill_into_the_turn_before_the_message() {
    let (core, llm, dir) = testutil::core(
        vec![ScriptedLlm::text("done"), ScriptedLlm::text(NOOP)],
        200_000,
    );
    let bot = new_bot(&core);
    put_skill(&skills::shared_dir(dir.path()), "greet", "");
    skills::sync(&core).unwrap();

    bots::send_user_message(&core, bot.id, "/skill:greet Taro".into()).unwrap();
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
    bots::send_user_input(
        &core,
        bot.id,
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
    let (core, _llm, dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    put_skill(&skills::shared_dir(dir.path()), "off", "");
    skills::sync(&core).unwrap();
    let off = rows(&core).into_iter().find(|s| s.name == "off").unwrap();
    skills::set_disabled(&core, off.id, true).unwrap();

    let err = bots::send_user_message(&core, bot.id, "/skill:nope-xyz".into()).unwrap_err();
    assert!(
        format!("{err:#}").contains("There is no skill `nope-xyz`"),
        "{err:#}"
    );
    let err = bots::send_user_message(&core, bot.id, "/skill:off".into()).unwrap_err();
    assert!(format!("{err:#}").contains("switched off"), "{err:#}");
    // A switched-off skill is not taken for a bare name: the text goes out as it is.
    bots::send_user_message(&core, bot.id, "/off".into()).unwrap();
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
        testutil::core((0..8).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
    let bot = new_bot(&core);
    assert_eq!(
        submit(&core, bot.id, "/compact".into()).await.unwrap(),
        Some(Done::NothingToCompact)
    );
    assert!(llm.seen.lock().unwrap().is_empty());

    assert_eq!(submit(&core, bot.id, "hello".into()).await.unwrap(), None);
    eventually(|| llm.seen.lock().unwrap().len() >= 2).await; // turn + memory pass
    let epoch = thread::epoch(&core, bot.thread_id).unwrap();
    assert_eq!(
        submit(&core, bot.id, "/compact the API plan".into())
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
        submit(&core, bot.id, "/settings".into()).await.unwrap(),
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

/// In a place only the owner's message is a command or invokes a skill (design-multi-speaker 5.3): anyone
/// else's `/compact` runs nothing and their `/skill:` stays text. The owner's `/compact` compacts the place.
#[tokio::test(flavor = "multi_thread")]
async fn in_a_place_only_the_owner_runs_commands_and_skills() {
    let (core, llm, dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    put_skill(&skills::bot_dir(dir.path(), bot.id), "quiz", "");
    skills::sync(&core).unwrap();
    let place = crate::places::ensure(
        &core,
        bot.id,
        &crate::places::NewPlace {
            platform: "discord".into(),
            kind: "channel".into(),
            guild_id: Some("g1".into()),
            channel_id: "c1".into(),
            name: "general".into(),
            tier: crate::places::Tier::Chat,
        },
    )
    .unwrap();

    for text in ["/compact", "/memory sync", "/settings"] {
        assert!(
            run_in_place(&core, place.id, false, text).await.is_none(),
            "{text}"
        );
    }
    assert_eq!(
        expand_in_place(&core, &place, false, "/skill:quiz now").unwrap(),
        "/skill:quiz now"
    );
    assert_eq!(
        expand_in_place(&core, &place, false, "/quiz").unwrap(),
        "/quiz"
    );
    assert!(llm.seen.lock().unwrap().is_empty());

    let done = run_in_place(&core, place.id, true, "/compact").await;
    assert_eq!(done.unwrap().unwrap(), Done::NothingToCompact);
    assert!(run_in_place(&core, place.id, true, "hello").await.is_none());
    let owner = expand_in_place(&core, &place, true, "/skill:quiz now").unwrap();
    assert!(
        owner.starts_with("<skill-invocation name=\"quiz\">") && owner.ends_with("/skill:quiz now"),
        "{owner}"
    );
    // A shared skill is not the bot's own: a `chat` place does not see it, even for the owner.
    put_skill(&skills::shared_dir(dir.path()), "greet", "");
    skills::sync(&core).unwrap();
    assert!(expand_in_place(&core, &place, true, "/skill:greet").is_err());
    assert_eq!(
        expand_in_place(&core, &place, true, "/greet").unwrap(),
        "/greet"
    );
}
