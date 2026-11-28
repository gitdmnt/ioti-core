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
