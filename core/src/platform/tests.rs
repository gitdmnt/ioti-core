use std::sync::Mutex;

use ioti_router::ScriptedLlm;

use super::*;
use crate::agent::testutil::{self, eventually};

const OWNER: &str = "100";

/// A message from `author` in channel 50 of server `group` (None: a DM).
fn message(id: u64, author: &str, group: Option<&str>, text: &str) -> Incoming {
    Incoming {
        id: id.to_string(),
        at_ms: 0,
        channel: ChannelRef {
            group: group.map(str::to_string),
            id: "50".into(),
            address: "1/50".into(),
            parent: None,
            name: String::new(),
        },
        author: Author {
            id: author.into(),
            name: "u".into(),
            speaker: 0,
            roles: Vec::new(),
        },
        text: text.into(),
        attachments: Vec::new(),
        mentioned: false,
        reply_to_bot: false,
        replayed: false,
    }
}

/// `message`, mentioning the bot.
fn to_bot(id: u64, author: &str, group: Option<&str>, text: &str) -> Incoming {
    Incoming {
        mentioned: true,
        ..message(id, author, group, text)
    }
}

fn aud(owner_mentions: bool) -> Audience {
    Audience {
        owners: vec![OWNER.into()],
        owner_mentions,
        ..Default::default()
    }
}

/// Whether `route` sends `m` to the main conversation (the old `accepts`).
fn main(aud: &Audience, m: &Incoming) -> bool {
    route(aud, m, 99) == Route::Main
}

#[test]
fn only_allowed_users_in_dms_or_mentioning_the_bot_in_a_server() {
    let on = aud(true);
    assert!(main(&on, &message(1, OWNER, None, "hi")));
    assert!(!main(&on, &message(1, "7", None, "hi")), "stranger");
    assert!(
        !main(&on, &message(1, OWNER, Some("3"), "hi")),
        "server message without a mention"
    );
    assert!(main(&on, &to_bot(1, OWNER, Some("3"), "hi")));
    assert!(!main(&aud(false), &to_bot(1, OWNER, Some("3"), "hi")));
    assert!(
        !main(&Audience::default(), &message(1, OWNER, None, "hi")),
        "nobody allowed"
    );
}

fn public(mode: Mode) -> Audience {
    Audience {
        public_groups: vec!["3".into()],
        default_mode: mode,
        ..aud(true)
    }
}

fn channel() -> ChannelKey {
    ChannelKey {
        group: Some("3".into()),
        id: "50".into(),
    }
}

#[test]
fn a_public_server_sorts_messages_by_the_channels_mode() {
    let hi = message(1, "7", Some("3"), "hi");
    let to = to_bot(1, "7", Some("3"), "hi");
    let addressed = Route::Channel {
        channel: channel(),
        addressed: true,
    };
    let m = public(Mode::Mention);
    assert_eq!(route(&m, &hi, 0), Route::Ignore);
    assert_eq!(route(&m, &to, 0), addressed);
    let reply = Incoming {
        reply_to_bot: true,
        ..hi.clone()
    };
    assert_eq!(route(&m, &reply, 0), addressed, "a reply to the bot");
    let l = public(Mode::Listen);
    assert_eq!(route(&l, &to, 99), addressed);
    assert_eq!(route(&l, &hi, 30), Route::Ambient(channel()), "default 30%");
    assert_eq!(
        route(&l, &hi, 29),
        Route::Channel {
            channel: channel(),
            addressed: false
        }
    );
    let o = public(Mode::Off);
    assert_eq!(route(&o, &to, 0), Route::Ignore);
    // A channel's own mode and rate beat the defaults.
    let mut c = public(Mode::Mention);
    c.channels.insert(
        "50".into(),
        ChannelRule {
            mode: Some(Mode::Listen),
            reply_rate: Some(100),
        },
    );
    assert_eq!(
        route(&c, &hi, 99),
        Route::Channel {
            channel: channel(),
            addressed: false
        }
    );
    // Another server stays as before.
    assert_eq!(route(&m, &to_bot(1, "7", Some("4"), ""), 0), Route::Ignore);
}

/// A Discord thread without a rule of its own follows its parent channel's (design-platform-abstraction 4.2).
#[test]
fn a_thread_follows_its_parent_channels_rule() {
    let mut c = public(Mode::Mention);
    c.channels.insert(
        "40".into(),
        ChannelRule {
            mode: Some(Mode::Off),
            reply_rate: None,
        },
    );
    let mut m = to_bot(1, "7", Some("3"), "hi");
    assert_ne!(route(&c, &m, 0), Route::Ignore);
    m.channel.parent = Some("40".into());
    assert_eq!(route(&c, &m, 0), Route::Ignore);
    c.channels.insert("50".into(), ChannelRule::default());
    assert_ne!(route(&c, &m, 0), Route::Ignore, "its own rule first");
}

#[test]
fn the_owner_in_a_public_server_goes_to_the_channel_and_calls_count() {
    let mut c = public(Mode::Mention);
    c.call_names = vec!["まなみ".into()];
    let addressed = Route::Channel {
        channel: channel(),
        addressed: true,
    };
    assert_eq!(route(&c, &to_bot(1, OWNER, Some("3"), "hi"), 0), addressed);
    assert_eq!(
        route(&c, &message(1, "7", Some("3"), "まなみちゃん、おはよう"), 0),
        addressed
    );
    assert_eq!(
        route(&c, &message(1, "7", Some("3"), "おはようまなみ"), 0),
        Route::Ignore
    );
    // The owner's DM stays in the main conversation.
    assert_eq!(route(&c, &message(1, OWNER, None, "hi"), 0), Route::Main);
}

#[test]
fn others_dms_need_member_dms() {
    let dm = message(1, "7", None, "hi");
    assert_eq!(route(&aud(true), &dm, 0), Route::Ignore);
    let mut c = aud(true);
    c.member_dms = true;
    assert_eq!(
        route(&c, &dm, 0),
        Route::Channel {
            channel: ChannelKey {
                group: None,
                id: "50".into()
            },
            addressed: true
        }
    );
}

#[test]
fn blocked_users_are_ignored_even_the_owner_everywhere() {
    let mut c = public(Mode::Listen);
    c.member_dms = true;
    c.blocked = vec![" 7 ".into(), OWNER.into()];
    for (author, group) in [
        ("7", Some("3")),
        ("7", None),
        (OWNER, None),
        (OWNER, Some("3")),
    ] {
        let m = to_bot(1, author, group, "hi");
        assert_eq!(route(&c, &m, 0), Route::Ignore);
    }
}

/// An entrance that records what core sends it.
#[derive(Default)]
struct Fake {
    audience: Mutex<Audience>,
    sent: Mutex<Vec<(Address, Outgoing)>>,
    typing: Mutex<Vec<bool>>,
}

impl Platform for Fake {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn audience(&self, _bot_id: i64) -> Audience {
        self.audience.lock().unwrap().clone()
    }

    fn channel_tools(&self) -> &'static [&'static str] {
        testutil::CHANNEL_TOOLS
    }

    fn online(&self, _bot_id: i64) -> bool {
        true
    }

    fn send<'a>(
        &'a self,
        _bot_id: i64,
        to: &'a Address,
        out: Outgoing,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        self.sent.lock().unwrap().push((to.clone(), out));
        Box::pin(async { Ok(()) })
    }

    fn typing(&self, _bot_id: i64, _at: &Address, on: bool) {
        self.typing.lock().unwrap().push(on);
    }
}

impl Fake {
    fn texts(&self) -> Vec<String> {
        let sent = self.sent.lock().unwrap();
        sent.iter().map(|(_, o)| o.text.clone()).collect()
    }
}

/// The bot of the fake entrance: connection `id`, whose main conversation is thread `id` (`testutil::Fixed`).
struct Bot {
    id: i64,
    thread_id: i64,
}

/// The ioti app's part in the main conversation: its turn's reply goes out where the conversation is.
struct Replies;

impl crate::TurnHooks for Replies {
    fn turn_ended(
        &self,
        core: &Arc<Core>,
        thread_id: i64,
        result: Option<(&str, ioti_router::StopReason)>,
        messages: &[ioti_router::Message],
    ) {
        turn_ended(core, thread_id, result, messages);
    }
}

/// A Core with a bot whose owner is `OWNER` on the fake entrance.
fn setup(turns: Vec<Vec<Content>>) -> (Arc<Core>, Bot, Arc<Fake>, tempfile::TempDir) {
    let (core, _llm, dir) = testutil::core_only(turns, 200_000);
    core.set_hooks(Arc::new(Replies)).unwrap();
    let t = testutil::conversation(&core);
    let bot = Bot {
        id: t,
        thread_id: t,
    };
    let fake = Arc::new(Fake::default());
    *fake.audience.lock().unwrap() = aud(true);
    register(&core, fake.clone());
    (core, bot, fake, dir)
}

fn input(core: &Core, bot: &Bot, origin: &str) {
    let msg = ioti_router::Message::User {
        content: vec![Content::Text { text: "x".into() }],
        timestamp: 0,
    };
    thread::append_input(core, bot.thread_id, &msg, origin).unwrap();
}

#[test]
fn replies_go_to_discord_while_the_user_last_wrote_there() {
    let (core, bot, _fake, _dir) = setup(vec![]);
    let to = ReplyTo {
        platform: "discord".into(),
        channel: "1/50".into(),
    };
    set_main_reply_to(&core, bot.id, Some(to));
    let at = |core: &Core| reply_target(core, bot.id).map(|(_, a)| a.channel);
    assert_eq!(at(&core), None, "nothing written yet");
    input(&core, &bot, "discord");
    assert_eq!(at(&core).as_deref(), Some("1/50"));
    assert!(away(&core, bot.id));
    input(&core, &bot, "system");
    assert_eq!(
        at(&core).as_deref(),
        Some("1/50"),
        "a task report keeps the conversation in Discord"
    );
    input(&core, &bot, "human");
    assert_eq!(at(&core), None, "typed in the app");
    assert!(!away(&core, bot.id));
    bot_removed(&core, bot.id);
    assert_eq!(main_reply_to(&core, bot.id), None);
}

#[tokio::test]
async fn send_text_attaches_local_images_and_html_from_allowed_roots() {
    let (core, bot, fake, dir) = setup(vec![]);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut png = Vec::new();
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    std::fs::write(work.join("cat.png"), &png).unwrap();
    std::fs::write(work.join("r.html"), "<p>r</p>").unwrap();
    let at = Address {
        channel: "1/50".into(),
        reply_to: None,
    };
    let text = "![猫](cat.png) [報告](r.html)";
    send_text(&core, bot.id, "discord", &at, text)
        .await
        .unwrap();
    core.set_image_roots(vec![dir.path().to_path_buf()]);
    send_text(&core, bot.id, "discord", &at, text)
        .await
        .unwrap();
    let sent = fake.sent.lock().unwrap();
    assert!(sent[0].1.files.is_empty());
    assert_eq!(sent[0].1.text, text);
    let names: Vec<&str> = sent[1].1.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["cat.png", "r.html"]);
    assert_eq!(sent[1].1.files[1].data, b"<p>r</p>");
    assert_eq!(reply::unmark(&sent[1].1.text), "猫 報告");
}

#[tokio::test]
async fn turn_keeps_its_destination_and_only_collects_started_tools() {
    let (core, bot, fake, _dir) = setup(vec![]);
    set_main_reply_to(
        &core,
        bot.id,
        Some(ReplyTo {
            platform: "discord".into(),
            channel: "1/50".into(),
        }),
    );
    input(&core, &bot, "discord");
    capture_turn(&core, bot.thread_id, None);
    core.emit(CoreEvent::Stream {
        thread_id: bot.thread_id,
        event: ioti_router::Event::ToolCallEnd {
            index: 0,
            id: "unrun".into(),
            name: "unrun".into(),
            arguments: serde_json::json!({}),
        },
    });
    for name in ["first", "second"] {
        core.emit(CoreEvent::ToolStarted {
            thread_id: bot.thread_id,
            name: name.into(),
            arguments: serde_json::json!({"name": name}),
        });
    }
    core.emit(CoreEvent::ToolStarted {
        thread_id: bot.thread_id + 100,
        name: "other".into(),
        arguments: serde_json::json!({}),
    });
    set_main_reply_to(
        &core,
        bot.id,
        Some(ReplyTo {
            platform: "discord".into(),
            channel: "1/60".into(),
        }),
    );
    turn_ended(
        &core,
        bot.id,
        Some(("answer", ioti_router::StopReason::Stop)),
        &[],
    );
    eventually(|| !fake.sent.lock().unwrap().is_empty()).await;
    let sent = fake.sent.lock().unwrap();
    assert_eq!(sent[0].0.channel, "1/50");
    assert_eq!(sent[0].1.text, "answer");
    assert_eq!(
        sent[0]
            .1
            .tool_calls
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

/// A main conversation's turn that answers `<no-reply/>` sends nothing; a failed one still sends the failure notice
/// alone.
#[tokio::test]
async fn main_no_reply_sends_nothing() {
    let (core, bot, fake, _dir) = setup(vec![]);
    set_main_reply_to(
        &core,
        bot.id,
        Some(ReplyTo {
            platform: "discord".into(),
            channel: "1/50".into(),
        }),
    );
    input(&core, &bot, "discord");
    let end = |reason| {
        capture_turn(&core, bot.thread_id, None);
        turn_ended(&core, bot.id, Some((channel::NO_REPLY, reason)), &[]);
    };
    end(ioti_router::StopReason::Stop);
    end(ioti_router::StopReason::Error);
    eventually(|| !fake.sent.lock().unwrap().is_empty()).await;
    let lang = i18n::lang(&core);
    assert_eq!(fake.texts(), [Msg::DiscordTurnFailed.text(lang)]);
}

/// The owner's message runs in the bot's thread with the entrance's origin, the indicator shows meanwhile, and
/// the answer goes back to where they wrote.
#[tokio::test]
async fn a_message_runs_in_the_bots_thread_and_the_answer_goes_back() {
    let (core, bot, fake, _dir) = setup(vec![
        ScriptedLlm::text("こんにちは"),
        ScriptedLlm::text(r#"{"ops":[]}"#),
    ]);
    receive(
        &core,
        bot.id,
        "discord",
        vec![message(10, OWNER, None, "やあ")],
    )
    .await
    .unwrap();
    assert_eq!(
        main_reply_to(&core, bot.id),
        Some(ReplyTo {
            platform: "discord".into(),
            channel: "1/50".into()
        })
    );
    eventually(|| fake.texts().iter().any(|t| t == "こんにちは")).await;
    let rows = thread::events(&core, bot.thread_id, None, 10).unwrap();
    let user = rows.iter().find(|r| r.origin.is_some()).unwrap();
    assert_eq!(user.origin.as_deref(), Some("discord"));
    assert!(
        rows.iter().all(|r| r.origin.as_deref() != Some("system")),
        "no open form: moving to Discord adds no note (the bot is not told where its reply goes)"
    );
    let (to, _) = fake.sent.lock().unwrap()[0].clone();
    assert_eq!(to.channel, "1/50");
    let typing = fake.typing.lock().unwrap().clone();
    assert_eq!(typing.first(), Some(&true));
    assert_eq!(typing.last(), Some(&false), "stopped when the turn ended");
}

struct Say(&'static str);

impl InputHook for Say {
    fn on_input(&self, _bot_id: i64, _p: &str, msg: &Incoming, _mode: Option<Mode>) -> HookResult {
        match msg.text.strip_prefix('!') {
            Some(_) => HookResult::Handled(Some(self.0.into())),
            None => HookResult::Pass,
        }
    }
}

#[tokio::test]
async fn a_message_the_hook_handled_is_answered_and_never_reaches_the_thread() {
    let (core, bot, fake, _dir) = setup(vec![]);
    set_hook(&core, Arc::new(Say("rolled 4")));
    let before = thread::events(&core, bot.thread_id, None, 100)
        .unwrap()
        .len();
    // The owner in a DM would be taken as input; the hook takes it first.
    let batch = vec![message(10, OWNER, None, "!dice 1d6")];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    assert_eq!(fake.texts(), ["rolled 4"]);
    assert_eq!(fake.sent.lock().unwrap()[0].0.channel, "1/50");
    assert_eq!(
        thread::events(&core, bot.thread_id, None, 100)
            .unwrap()
            .len(),
        before,
        "no input, no turn, no thread rows"
    );
    assert_eq!(
        main_reply_to(&core, bot.id),
        None,
        "the reply channel does not move"
    );
}

#[tokio::test]
async fn the_hook_sees_the_mode_but_not_blocked_users() {
    struct Seen(Mutex<Vec<(String, Option<Mode>)>>);
    impl InputHook for Arc<Seen> {
        fn on_input(&self, _b: i64, _p: &str, msg: &Incoming, mode: Option<Mode>) -> HookResult {
            self.0.lock().unwrap().push((msg.author.id.clone(), mode));
            HookResult::Pass
        }
    }
    let (core, bot, fake, _dir) = setup(vec![]);
    let mut c = public(Mode::Off);
    c.blocked = vec!["7".into()];
    *fake.audience.lock().unwrap() = c;
    let seen = Arc::new(Seen(Mutex::default()));
    set_hook(&core, Arc::new(seen.clone()));
    let batch = vec![
        message(10, "7", Some("3"), "x"),
        message(11, "8", Some("3"), "x"),
        message(12, "8", Some("4"), "x"),
    ];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    assert_eq!(
        *seen.0.lock().unwrap(),
        [("8".into(), Some(Mode::Off)), ("8".into(), None)],
        "the blocked author never reaches the hook"
    );
    assert!(fake.sent.lock().unwrap().is_empty());
}

/// A built-in command of the owner runs on its own and is answered where they wrote, not given to the model.
#[tokio::test]
async fn an_owners_command_is_answered_where_it_was_written() {
    let (core, bot, fake, _dir) = setup(vec![]);
    receive(
        &core,
        bot.id,
        "discord",
        vec![message(10, OWNER, None, "/compact")],
    )
    .await
    .unwrap();
    eventually(|| !fake.sent.lock().unwrap().is_empty()).await;
    assert!(fake.typing.lock().unwrap().is_empty(), "no turn");
    assert!(
        thread::load_live(&core, bot.thread_id)
            .unwrap()
            .1
            .is_empty()
    );
}

// ---- channels (P7) ------------------------------------------------------------------------------------------

/// Answers a channel's turn with `answer` of the last message the turn reads, any other request (the update pass)
/// with no change.
struct Echo {
    answer: fn(&str) -> String,
    seen: Mutex<Vec<String>>,
}

impl ioti_router::Llm for Echo {
    fn stream(
        &self,
        model: &ioti_router::Model,
        ctx: &ioti_router::Context,
        opts: &ioti_router::StreamOptions,
    ) -> ioti_router::EventStream {
        let channel = ctx
            .system
            .iter()
            .any(|s| s.text.contains("# Who is talking"));
        let text = match channel {
            true => {
                let last = ctx.messages.iter().rev().find_map(|m| match m {
                    ioti_router::Message::User { .. } => Some(thread::visible_text(m)),
                    _ => None,
                });
                let last = last.unwrap_or_default();
                self.seen.lock().unwrap().push(last.clone());
                (self.answer)(&last)
            }
            false => r#"{"ops":[]}"#.into(),
        };
        ScriptedLlm::new([ScriptedLlm::text(&text)]).stream(model, ctx, opts)
    }
}

/// A Core whose bot has the public server 3 (mention mode) on the fake entrance, its channels' turns answered by
/// `answer`, and a short wait.
fn public_setup(
    answer: fn(&str) -> String,
) -> (Arc<Core>, Bot, Arc<Fake>, Arc<Echo>, tempfile::TempDir) {
    let llm = Arc::new(Echo {
        answer,
        seen: Mutex::default(),
    });
    let (core, dir) = testutil::core_only_on(llm.clone());
    core.set_hooks(Arc::new(Replies)).unwrap();
    let t = testutil::conversation(&core);
    let bot = Bot {
        id: 1,
        thread_id: t,
    };
    let fake = Arc::new(Fake::default());
    *fake.audience.lock().unwrap() = public(Mode::Mention);
    register(&core, fake.clone());
    *core.platforms.waits.lock().unwrap() =
        Some((Duration::from_millis(150), Duration::from_secs(2)));
    (core, bot, fake, llm, dir)
}

/// `to_bot` from speaker `speaker` in channel `channel` (`1/<channel>`) of server 3.
fn in_channel(id: u64, speaker: i64, channel: &str, text: &str) -> Incoming {
    let mut m = to_bot(id, &speaker.to_string(), Some("3"), text);
    m.author.speaker = speaker;
    m.author.name = format!("p{speaker}");
    m.channel.id = channel.into();
    m.channel.address = format!("1/{channel}");
    m.channel.name = format!("#c{channel}");
    m
}

fn conversation_of(core: &Core, address: &str) -> i64 {
    let ch = thread::Channel {
        platform: "discord".into(),
        address: address.into(),
        label: String::new(),
    };
    thread::find_channel(core, &ch).unwrap().unwrap()
}

fn replies(fake: &Fake) -> Vec<(Address, String)> {
    let sent = fake.sent.lock().unwrap();
    sent.iter()
        .map(|(a, o)| (a.clone(), o.text.clone()))
        .collect()
}

fn echo(last: &str) -> String {
    let said = channel::unmark(last);
    format!("re: {}", said.trim())
}

/// Two channels' conversations answer each in their own channel; the main conversation hears none of it.
#[tokio::test(flavor = "multi_thread")]
async fn two_channels_answer_each_in_their_own() {
    let (core, bot, fake, _llm, _dir) = public_setup(echo);
    let batch = vec![
        in_channel(10, 7, "50", "apple"),
        in_channel(11, 8, "60", "banana"),
    ];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    eventually(|| replies(&fake).len() == 2).await;
    let mut sent = replies(&fake);
    sent.sort_by(|a, b| a.0.channel.cmp(&b.0.channel));
    let at = |c: &str| Address {
        channel: c.into(),
        reply_to: None,
    };
    assert_eq!(
        sent,
        [
            (at("1/50"), "re: apple".to_string()),
            (at("1/60"), "re: banana".to_string())
        ],
        "nobody wrote after them: no reply reference"
    );
    let a = conversation_of(&core, "1/50");
    assert_eq!(thread::channel(&core, a).unwrap().unwrap().label, "#c50");
    let rows = thread::events(&core, a, None, 10).unwrap();
    let user = rows.iter().find(|r| r.origin.is_some()).unwrap();
    assert_eq!(user.origin.as_deref(), Some("discord"));
    assert!(texts_of(&core, a)[0].starts_with(r#"<msg from="p7" speaker="s7" at="#));
    assert!(texts_of(&core, a)[0].contains(r#" to="you">"#));
    assert!(texts_of(&core, bot.thread_id).is_empty());
    assert_eq!(
        main_reply_to(&core, bot.id),
        None,
        "the main reply channel stays"
    );
    eventually(|| fake.typing.lock().unwrap().last() == Some(&false)).await;
}

fn texts_of(core: &Core, thread_id: i64) -> Vec<String> {
    let live = thread::load_live(core, thread_id).unwrap().1;
    live.iter().map(thread::visible_text).collect()
}

/// Messages written one after another while the bot waits go in as one input, marked each with its writer.
#[tokio::test(flavor = "multi_thread")]
async fn messages_written_together_are_one_input() {
    let (core, bot, fake, llm, _dir) = public_setup(echo);
    for (id, speaker, text) in [(10, 7, "one"), (11, 8, "two"), (12, 7, "three")] {
        let m = in_channel(id, speaker, "50", text);
        receive(&core, bot.id, "discord", vec![m]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eventually(|| !replies(&fake).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let seen = llm.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "one turn: {seen:?}");
    let t = conversation_of(&core, "1/50");
    let inputs: Vec<String> = (texts_of(&core, t).into_iter())
        .filter(|s| s.starts_with("<msg "))
        .collect();
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert_eq!(channel::speakers_in(&inputs[0]), [7, 8]);
    assert_eq!(channel::unmark(&inputs[0]), "one\ntwo\nthree");
    assert_eq!(replies(&fake).len(), 1);
}

/// A reply refers to the newest message of its turn when someone wrote in the channel since.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_refers_to_its_message_when_others_wrote_since() {
    let (core, bot, fake, _llm, _dir) = public_setup(echo);
    let mut chatter = in_channel(11, 8, "50", "unrelated");
    chatter.mentioned = false;
    let batch = vec![in_channel(10, 7, "50", "question"), chatter];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    let (at, text) = replies(&fake)[0].clone();
    assert_eq!(text, "re: question", "the chatter was not for the bot");
    assert_eq!(at.reply_to.as_deref(), Some("10"));
}

/// A turn that answers `<no-reply/>` sends nothing; the mark stays in the thread.
#[tokio::test(flavor = "multi_thread")]
async fn no_reply_sends_nothing() {
    let (core, bot, fake, _llm, _dir) = public_setup(|_| channel::NO_REPLY.into());
    let batch = vec![in_channel(10, 7, "50", "hm")];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    eventually(|| {
        thread::find_channel(
            &core,
            &thread::Channel {
                platform: "discord".into(),
                address: "1/50".into(),
                label: String::new(),
            },
        )
        .unwrap()
        .is_some_and(|t| texts_of(&core, t).iter().any(|s| s == channel::NO_REPLY))
    })
    .await;
    eventually(|| fake.typing.lock().unwrap().last() == Some(&false)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(fake.sent.lock().unwrap().is_empty(), "{:?}", replies(&fake));
}

/// In a channel the owner's built-in command runs on the channel's conversation and is answered there; someone
/// else's is a message like any other.
#[tokio::test(flavor = "multi_thread")]
async fn in_a_channel_only_the_owners_command_runs() {
    let (core, bot, fake, llm, _dir) = public_setup(echo);
    let mut own = in_channel(10, 7, "50", "/compact");
    own.author.id = OWNER.into();
    receive(&core, bot.id, "discord", vec![own]).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    assert_eq!(replies(&fake)[0].0.channel, "1/50");
    assert!(llm.seen.lock().unwrap().is_empty(), "no turn");
    let theirs = in_channel(11, 8, "50", "/compact");
    receive(&core, bot.id, "discord", vec![theirs])
        .await
        .unwrap();
    eventually(|| replies(&fake).len() == 2).await;
    assert_eq!(replies(&fake)[1].1, "re: /compact");
}

/// A bot with a role has no owner: even a listed one writing `/compact` in a channel writes a message like any other
/// (its commands are Discord's own slash commands).
#[tokio::test(flavor = "multi_thread")]
async fn with_a_role_a_slash_message_is_a_message() {
    let (core, bot, fake, llm, _dir) = public_setup(echo);
    let mut aud = by_role(Mode::Mention);
    aud.owners = vec![OWNER.into()];
    *fake.audience.lock().unwrap() = aud;
    let mut own = member(in_channel(10, 7, "50", "/compact"));
    own.author.id = OWNER.into();
    receive(&core, bot.id, "discord", vec![own]).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    assert_eq!(replies(&fake)[0].1, "re: /compact", "a turn, not a command");
    assert!(!llm.seen.lock().unwrap().is_empty());
}

// ---- listen (P8) --------------------------------------------------------------------------------------------

/// `listen` answers a message not aimed at the bot when the roll (0..100) is below `reply_rate`: 0 never, 100
/// always, and a roll of `u8::MAX` (a message read again late) never.
#[test]
fn reply_rate_is_compared_with_a_roll_of_0_to_99() {
    let hi = message(1, "7", Some("3"), "hi");
    let unasked = Route::Channel {
        channel: channel(),
        addressed: false,
    };
    let at = |rate: u8| {
        let mut c = public(Mode::Listen);
        let rule = ChannelRule {
            mode: None,
            reply_rate: Some(rate),
        };
        c.channels.insert("50".into(), rule);
        c
    };
    assert_eq!(route(&at(30), &hi, 29), unasked);
    assert_eq!(route(&at(30), &hi, 30), Route::Ambient(channel()));
    assert_eq!(route(&at(0), &hi, 0), Route::Ambient(channel()), "0: never");
    assert_eq!(route(&at(100), &hi, 99), unasked, "100: always");
    assert_eq!(route(&at(100), &hi, u8::MAX), Route::Ambient(channel()));
}

/// `public_setup` in `listen` mode, answering nothing unasked.
fn listen_setup() -> (Arc<Core>, Bot, Arc<Fake>, Arc<Echo>, tempfile::TempDir) {
    let (core, bot, fake, llm, dir) = public_setup(echo);
    let mut a = public(Mode::Listen);
    let rule = ChannelRule {
        mode: None,
        reply_rate: Some(0),
    };
    a.channels.insert("50".into(), rule);
    *fake.audience.lock().unwrap() = a;
    (core, bot, fake, llm, dir)
}

/// `in_channel` in channel 50, not aimed at the bot, written `ago_ms` before now.
fn chatter(id: u64, speaker: i64, text: &str, ago_ms: i64) -> Incoming {
    let mut m = in_channel(id, speaker, "50", text);
    m.mentioned = false;
    m.at_ms = crate::now_ms() - ago_ms;
    m
}

fn the_channel(core: &Core) -> Option<i64> {
    let ch = thread::Channel {
        platform: "discord".into(),
        address: "1/50".into(),
        label: String::new(),
    };
    thread::find_channel(core, &ch).unwrap()
}

/// Messages only heard start no turn: no conversation, no indicator, nothing sent.
#[tokio::test(flavor = "multi_thread")]
async fn messages_only_heard_start_no_turn() {
    let (core, bot, fake, llm, _dir) = listen_setup();
    let batch = vec![chatter(10, 7, "lunch?", 0), chatter(11, 8, "sure", 0)];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(the_channel(&core), None, "no conversation, so no input");
    assert!(llm.seen.lock().unwrap().is_empty(), "no turn");
    assert!(fake.typing.lock().unwrap().is_empty());
    assert!(fake.sent.lock().unwrap().is_empty());
}

/// What was only heard goes in with the next input of the channel's conversation, in the order they came (also what
/// came while the bot waited), and only once; the reply still refers to the message aimed at the bot.
#[tokio::test(flavor = "multi_thread")]
async fn messages_only_heard_go_in_with_the_next_input() {
    let (core, bot, fake, llm, _dir) = listen_setup();
    let mut ask = in_channel(12, 7, "50", "まなみ, which?");
    ask.at_ms = crate::now_ms();
    let batch = vec![
        chatter(10, 8, "ramen", 2000),
        chatter(11, 9, "curry", 1000),
        ask,
        chatter(13, 8, "either is fine", 0),
    ];
    receive(&core, bot.id, "discord", batch).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    let t = conversation_of(&core, "1/50");
    let inputs: Vec<String> = (texts_of(&core, t).into_iter())
        .filter(|s| s.starts_with("<msg "))
        .collect();
    assert_eq!(inputs.len(), 1, "{inputs:?}");
    assert_eq!(
        channel::unmark(&inputs[0]),
        "ramen\ncurry\nまなみ, which?\neither is fine"
    );
    assert_eq!(channel::speakers_in(&inputs[0]), [8, 9, 7]);
    assert_eq!(inputs[0].matches(r#" to="you""#).count(), 1);
    assert_eq!(llm.seen.lock().unwrap().len(), 1, "one turn");
    assert_eq!(replies(&fake)[0].0.reply_to.as_deref(), Some("12"));
    // Taken once: the next input has only what came since.
    let mut again = in_channel(14, 7, "50", "and you?");
    again.at_ms = crate::now_ms();
    receive(&core, bot.id, "discord", vec![again])
        .await
        .unwrap();
    eventually(|| replies(&fake).len() == 2).await;
    let inputs: Vec<String> = (texts_of(&core, t).into_iter())
        .filter(|s| s.starts_with("<msg "))
        .collect();
    assert_eq!(channel::unmark(&inputs[1]), "and you?");
}

/// A message received as it was written rolls `reply_rate` whatever its time says; one the entrance read again
/// (`replayed`) is only heard, even at `reply_rate` 100, and goes in with the next input.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_message_read_again_is_kept_from_reply_rate() {
    let (core, bot, fake, llm, _dir) = listen_setup();
    let mut a = public(Mode::Listen);
    let rule = ChannelRule {
        mode: None,
        reply_rate: Some(100),
    };
    a.channels.insert("50".into(), rule);
    *fake.audience.lock().unwrap() = a;
    let mut again = chatter(10, 8, "while you were away", 10 * 60_000);
    again.replayed = true;
    receive(&core, bot.id, "discord", vec![again])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(llm.seen.lock().unwrap().is_empty(), "no turn");
    assert_eq!(the_channel(&core), None);
    let live = chatter(11, 8, "written long ago by the clock", 10 * 60_000);
    receive(&core, bot.id, "discord", vec![live]).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    assert_eq!(llm.seen.lock().unwrap().len(), 1, "answered unasked");
    let t = conversation_of(&core, "1/50");
    let input = (texts_of(&core, t).into_iter())
        .find(|s| s.starts_with("<msg "))
        .unwrap();
    assert_eq!(
        channel::unmark(&input),
        "while you were away\nwritten long ago by the clock"
    );
}

// ---- one role (no owner) -------------------------------------------------------------------------------------

const ROLE: i64 = 77;

fn by_role(mode: Mode) -> Audience {
    Audience {
        role: Some(ROLE),
        default_mode: mode,
        ..Default::default()
    }
}

/// `m` written by someone who holds the role.
fn member(mut m: Incoming) -> Incoming {
    m.author.roles = vec![3, ROLE];
    m
}

/// Whoever holds the role is heard in a DM and in a channel of any server, the others never; a DM and a channel
/// are each their own conversation and nothing goes to the main one.
#[test]
fn whoever_holds_the_role_is_heard_in_dms_and_channels() {
    let a = by_role(Mode::Mention);
    let dm = message(1, "7", None, "hi");
    let key = |group: Option<&str>| ChannelKey {
        group: group.map(str::to_string),
        id: "50".into(),
    };
    let to = |group: Option<&str>| Route::Channel {
        channel: key(group),
        addressed: true,
    };
    assert_eq!(route(&a, &dm, 0), Route::Ignore, "no role");
    assert_eq!(route(&a, &member(dm.clone()), 0), to(None));
    for g in ["3", "4"] {
        let hi = message(1, "7", Some(g), "hi");
        assert_eq!(route(&a, &to_bot(1, "7", Some(g), "hi"), 0), Route::Ignore);
        assert_eq!(
            route(&a, &member(to_bot(1, "7", Some(g), "hi")), 0),
            to(Some(g))
        );
        assert_eq!(route(&a, &member(hi), 0), Route::Ambient(key(Some(g))));
    }
    // The owner has no say: without the role they are ignored too, with it they are one of the members.
    let mut c = by_role(Mode::Mention);
    c.owners = vec![OWNER.into()];
    assert_eq!(route(&c, &message(1, OWNER, None, "hi"), 0), Route::Ignore);
    assert_eq!(
        route(&c, &member(message(1, OWNER, None, "hi")), 0),
        to(None)
    );
    // A blocked member stays blocked.
    c.blocked = vec!["7".into()];
    assert_eq!(route(&c, &member(dm), 0), Route::Ignore);
}

/// Off ignores, mention only keeps what it hears, listen rolls `reply_rate` on each message.
#[test]
fn the_role_uses_the_channels_mode() {
    let hi = member(message(1, "7", Some("3"), "hi"));
    assert_eq!(route(&by_role(Mode::Off), &hi, 0), Route::Ignore);
    assert_eq!(
        route(&by_role(Mode::Mention), &hi, 0),
        Route::Ambient(channel())
    );
    let l = by_role(Mode::Listen);
    assert_eq!(
        route(&l, &hi, 29),
        Route::Channel {
            channel: channel(),
            addressed: false
        }
    );
    assert_eq!(route(&l, &hi, 30), Route::Ambient(channel()));
}

/// A `mention` channel keeps what it hears and gives it with the next input; the DM of each user is a conversation
/// of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_mention_channel_gives_what_it_heard_with_the_next_input() {
    let (core, bot, fake, _llm, _dir) = public_setup(echo);
    *fake.audience.lock().unwrap() = by_role(Mode::Mention);
    let mut a = member(chatter(10, 8, "ramen", 0));
    a.channel.group = Some("4".into());
    let mut ask = member(in_channel(11, 7, "50", "which?"));
    ask.channel.group = Some("4".into());
    receive(&core, bot.id, "discord", vec![a]).await.unwrap();
    let outsider = chatter(12, 9, "secret", 0);
    receive(&core, bot.id, "discord", vec![outsider])
        .await
        .unwrap();
    assert_eq!(the_channel(&core), None, "only heard: no conversation");
    receive(&core, bot.id, "discord", vec![ask]).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    let t = conversation_of(&core, "1/50");
    let input = (texts_of(&core, t).into_iter())
        .find(|s| s.starts_with("<msg "))
        .unwrap();
    assert_eq!(channel::unmark(&input), "ramen\nwhich?");
    // Two users' DMs are two conversations.
    let dm = |id: u64, user: &str, channel: &str| {
        let mut m = member(message(id, user, None, "hello"));
        m.channel.id = channel.into();
        m.channel.address = format!("1/{channel}");
        m
    };
    receive(
        &core,
        bot.id,
        "discord",
        vec![dm(20, "7", "70"), dm(21, "8", "80")],
    )
    .await
    .unwrap();
    eventually(|| replies(&fake).len() == 3).await;
    let (a, b) = (
        conversation_of(&core, "1/70"),
        conversation_of(&core, "1/80"),
    );
    assert!(a != b && a != t && b != t);
}

/// `reply_rate` is rolled on every message, however long ago it was written.
#[tokio::test(flavor = "multi_thread")]
async fn the_role_rolls_reply_rate_on_every_message_without_a_time_limit() {
    let (core, bot, fake, llm, _dir) = public_setup(echo);
    let mut a = by_role(Mode::Listen);
    a.channels.insert(
        "50".into(),
        ChannelRule {
            mode: None,
            reply_rate: Some(100),
        },
    );
    *fake.audience.lock().unwrap() = a;
    let old = member(chatter(10, 8, "while you were away", 10 * 60_000));
    receive(&core, bot.id, "discord", vec![old]).await.unwrap();
    eventually(|| !replies(&fake).is_empty()).await;
    assert_eq!(llm.seen.lock().unwrap().len(), 1, "answered unasked");
}

// ---- routines (P9) ------------------------------------------------------------------------------------------

/// A routine of a channel's conversation (design-multi-speaker 7.2) runs there as a system input and its reply is
/// posted in the channel, not as a reply to anyone; one of the main conversation still runs there and posts
/// nothing in the channel. Both ends are told as before (`CoreEvent::RoutineEnded`).
#[tokio::test(flavor = "multi_thread")]
async fn a_routine_of_a_channel_posts_its_reply_there() {
    use crate::routines::{self, RoutineInput};
    let (core, bot, fake, llm, _dir) = public_setup(|_| "good morning".into());
    assert_eq!(bot.thread_id, bot.id, "connection 1's main conversation");
    let ch = thread::Channel {
        platform: "discord".into(),
        address: "1/50".into(),
        label: "#c50".into(),
    };
    let initial: Vec<String> = (testutil::CHANNEL_TOOLS.iter())
        .map(|s| s.to_string())
        .collect();
    let t = core.channel_thread(bot.id, &ch, &initial).unwrap();
    let input = RoutineInput {
        bot_id: 0,
        cron: "0 8 * * *".into(),
        prompt: "greet everyone".into(),
        enabled: true,
    };
    let mut events = core.events.subscribe();
    let mut ended = async || loop {
        if let crate::CoreEvent::RoutineEnded {
            thread_id, text, ..
        } = events.recv().await.unwrap()
        {
            return (thread_id, text);
        }
    };

    let r = routines::create_in(&core, t, &input).unwrap();
    routines::fire(core.clone(), r).await;
    assert_eq!(ended().await, (t, "good morning".to_string()));
    eventually(|| !replies(&fake).is_empty()).await;
    let to = Address {
        channel: "1/50".into(),
        reply_to: None,
    };
    assert_eq!(replies(&fake), [(to, "good morning".to_string())]);
    assert!(texts_of(&core, t)[0].contains("greet everyone"));
    assert_eq!(llm.seen.lock().unwrap().len(), 1);
    assert!(texts_of(&core, bot.thread_id).is_empty());

    let r = routines::create_in(&core, bot.thread_id, &input).unwrap();
    routines::fire(core.clone(), r).await;
    assert_eq!(ended().await, (bot.thread_id, r#"{"ops":[]}"#.to_string()));
    assert!(texts_of(&core, bot.thread_id)[0].contains("greet everyone"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(replies(&fake).len(), 1, "nothing more in the channel");
}

// ---- conversation_search over the channels (thread_scopes) -----------------------------------------------------

/// The shape of the host with no `bot` kind and a role (Manami): channels and DMs link to `all`, so what a member
/// said in channel A is found from a DM and from channel B, and what someone without the role said is not there.
#[tokio::test(flavor = "multi_thread")]
async fn a_role_hosts_channels_find_each_other() {
    use crate::agent::{Tool, ToolCx};
    let (core, bot, fake, _llm, _dir) = public_setup(echo);
    *fake.audience.lock().unwrap() = by_role(Mode::Mention);
    let mut a = member(in_channel(10, 7, "50", "the quarterly zebra budget"));
    a.channel.group = Some("4".into());
    receive(&core, bot.id, "discord", vec![a]).await.unwrap();
    let outsider = in_channel(11, 9, "50", "an outsider walrus plan");
    receive(&core, bot.id, "discord", vec![outsider])
        .await
        .unwrap();
    let mut b = member(in_channel(12, 7, "60", "hello from b"));
    b.channel.group = Some("4".into());
    let mut dm = member(message(13, "7", None, "hello from dm"));
    dm.channel.id = "70".into();
    dm.channel.address = "1/70".into();
    dm.author.speaker = 7;
    receive(&core, bot.id, "discord", vec![b, dm])
        .await
        .unwrap();
    eventually(|| replies(&fake).len() == 3).await;
    let (ta, tb, td) = (
        conversation_of(&core, "1/50"),
        conversation_of(&core, "1/60"),
        conversation_of(&core, "1/70"),
    );
    let search = async |from: i64, q: &str| {
        let cx = ToolCx {
            thread_id: from,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        };
        let out = crate::tools::conversation::Search { core: core.clone() }
            .call(serde_json::json!({ "query": q }), &cx)
            .await;
        assert!(!out.is_error, "{out:?}");
        format!("{out:?}")
    };
    for from in [tb, td] {
        let out = search(from, "zebra").await;
        assert!(out.contains(&format!("thread {ta} ")), "{out}");
        assert!(!search(from, "walrus").await.contains("thread "));
    }
}

/// Serves `body` to every request on a local port; returns the server's base URL.
fn serve(body: Vec<u8>) -> String {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut req = Vec::new();
            let mut buf = [0; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(&body);
        }
    });
    url
}

fn png() -> Vec<u8> {
    let mut png = Vec::new();
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    png
}

fn attachment(name: &str, mime: &str, body: &[u8]) -> Attachment {
    Attachment {
        name: name.into(),
        mime: Some(mime.into()),
        size: body.len() as u64,
        url: format!("{}/{name}", serve(body.to_vec())),
    }
}

#[test]
fn an_attachments_name_is_made_a_safe_file_name() {
    for (name, safe) in [
        ("notes.txt", "notes.txt"),
        ("../../etc/passwd", "passwd"),
        ("a\\b\\c.png", "c.png"),
        ("..", "attachment"),
        ("dir/", "attachment"),
        ("", "attachment"),
        ("  .env ", "env"),
        ("a\nb.txt", "ab.txt"),
        ("報告 1.pdf", "報告 1.pdf"),
    ] {
        assert_eq!(upload_name(name), safe, "{name:?}");
    }
}

#[test]
fn a_taken_name_is_numbered_and_nothing_is_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join(UPLOAD_DIR);
    let saved: Vec<String> = [
        ("a.txt", "1"),
        ("a.txt", "2"),
        ("x/a.txt", "3"),
        ("b", "4"),
        ("b", "5"),
    ]
    .iter()
    .map(|(n, b)| save_upload(&up, n, b.as_bytes()).unwrap())
    .collect();
    assert_eq!(saved, ["a.txt", "a-1.txt", "a-2.txt", "b", "b-1"]);
    for (name, body) in saved.iter().zip(["1", "2", "3", "4", "5"]) {
        assert_eq!(std::fs::read_to_string(up.join(name)).unwrap(), body);
    }
}

/// An image is fetched once: saved, and read for the model when it takes images; counted as skipped when not.
#[tokio::test]
async fn an_image_is_saved_and_passed_to_the_model_from_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join(UPLOAD_DIR);
    let png = png();
    let a = attachment("cat.png", "image/png", &png);
    let (line, img, skipped) = take_attachment(&a, Some(&up), true).await;
    let size = png.len();
    assert_eq!(
        line.as_deref(),
        Some(format!("[attachment cat.png ({size} bytes) saved: .user_uploaded/cat.png]").as_str())
    );
    assert!(matches!(img, Some(Content::Image { .. })));
    assert!(!skipped);
    assert_eq!(std::fs::read(up.join("cat.png")).unwrap(), png);
    let (line, img, skipped) = take_attachment(&a, Some(&up), false).await;
    assert!(line.unwrap().contains("saved: .user_uploaded/cat-1.png]"));
    assert!(img.is_none());
    assert!(skipped, "the model takes no images");
    let (line, _, skipped) = take_attachment(&a, None, false).await;
    assert_eq!(line, None, "an image not saved has no line");
    assert!(skipped);
}

/// The main conversation's attachments are saved in its working directory and named in its input; an image the
/// model cannot take is still saved and counted as skipped.
#[tokio::test]
async fn the_main_conversation_saves_attachments_in_its_working_directory() {
    let (core, bot, fake, dir) = setup(vec![
        ScriptedLlm::text("ok"),
        ScriptedLlm::text(r#"{"ops":[]}"#),
    ]);
    let png = png();
    let mut m = message(10, OWNER, None, "見て");
    m.attachments = vec![
        attachment("notes.txt", "text/plain", b"hello"),
        attachment("cat.png", "image/png", &png),
    ];
    let urls: Vec<String> = m.attachments.iter().map(|a| a.url.clone()).collect();
    receive(&core, bot.id, "discord", vec![m]).await.unwrap();
    eventually(|| fake.texts().iter().any(|t| t == "ok")).await;
    let up = dir.path().join("work").join(UPLOAD_DIR);
    assert_eq!(std::fs::read(up.join("notes.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(up.join("cat.png")).unwrap(), png);
    let input = texts_of(&core, bot.thread_id).join("\n");
    assert!(
        input.contains(&format!(
            "[attachment notes.txt (5 bytes) saved: .user_uploaded/notes.txt] {}",
            urls[0]
        )),
        "{input}"
    );
    let image_line = format!(
        "[attachment cat.png ({} bytes) saved: .user_uploaded/cat.png]",
        png.len()
    );
    assert!(input.contains(&image_line), "{input}");
    let notice = Msg::DiscordImagesSkipped {
        n: 1,
        unsupported: true,
    }
    .text(i18n::lang(&core));
    assert!(fake.texts().contains(&notice));
}

/// A channel's message with only an image goes in with the line naming where it was saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_channels_image_only_message_goes_in_with_where_it_was_saved() {
    let (core, bot, fake, _llm, dir) = public_setup(echo);
    let png = png();
    let mut m = in_channel(10, 7, "50", "");
    m.attachments = vec![attachment("cat.png", "image/png", &png)];
    receive(&core, bot.id, "discord", vec![m]).await.unwrap();
    eventually(|| replies(&fake).iter().any(|(_, t)| t.starts_with("re: "))).await;
    let up = dir.path().join("work").join(UPLOAD_DIR);
    assert_eq!(std::fs::read(up.join("cat.png")).unwrap(), png);
    let t = conversation_of(&core, "1/50");
    let input = texts_of(&core, t).join("\n");
    assert!(input.contains("saved: .user_uploaded/cat.png]"), "{input}");
}
