use ioti_router::ScriptedLlm;

use super::*;
use crate::agent::testutil::{self, eventually};
use crate::bots::{Bot, BotInput};
use crate::thread;

const ME: u64 = 900;
const OWNER: u64 = 100;

/// A Discord message as the gateway sends it.
fn message(id: u64, author: u64, guild: Option<u64>, content: &str, mentions: &[u64]) -> DMessage {
    let user = |id: u64| serde_json::json!({"id": id.to_string(), "username": "u", "discriminator": "0", "avatar": null, "public_flags": 0});
    let mut m = serde_json::json!({
        "id": id.to_string(),
        "channel_id": "50",
        "author": user(author),
        "content": content,
        "timestamp": "2026-11-26T10:00:00.000000+00:00",
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": mentions.iter().map(|&u| user(u)).collect::<Vec<_>>(),
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0,
    });
    if let Some(g) = guild {
        m["guild_id"] = g.to_string().into();
    }
    serde_json::from_value(m).unwrap()
}

fn cfg(server_mentions: bool) -> BotConfig {
    BotConfig {
        owners: vec![OWNER.to_string()],
        server_mentions,
        ..Default::default()
    }
}

#[test]
fn only_allowed_users_in_dms_or_mentioning_the_bot_in_a_server() {
    let me = Id::new_checked(ME);
    let on = cfg(true);
    assert!(main(&on, me, &message(1, OWNER, None, "hi", &[])));
    assert!(!main(&on, me, &message(1, 7, None, "hi", &[])), "stranger");
    assert!(!main(&on, me, &message(1, ME, None, "hi", &[])), "itself");
    assert!(
        !main(&on, me, &message(1, OWNER, Some(3), "hi", &[])),
        "server message without a mention"
    );
    assert!(main(
        &on,
        me,
        &message(1, OWNER, Some(3), "<@900> hi", &[ME])
    ));
    assert!(!main(
        &cfg(false),
        me,
        &message(1, OWNER, Some(3), "<@900> hi", &[ME])
    ));
    assert!(
        !main(
            &BotConfig::default(),
            me,
            &message(1, OWNER, None, "hi", &[])
        ),
        "nobody allowed"
    );
}

/// Whether `route` sends `m` to the main conversation (the old `accepts`).
fn main(cfg: &BotConfig, me: Option<Id<UserMarker>>, m: &DMessage) -> bool {
    route(cfg, me, m, 99) == Route::Main
}

#[test]
fn the_bots_own_mention_is_dropped_from_the_text() {
    let m = message(1, OWNER, Some(3), "<@900> 今日の予定は？ <@!900>", &[ME]);
    assert_eq!(clean_text(&m, Id::new_checked(ME)), "今日の予定は？");
}

#[test]
fn config_defaults_and_entries_per_bot() {
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    assert_eq!(config(&core, 3), BotConfig::default());
    assert!(BotConfig::default().server_mentions);
    let saved = serde_json::json!({"3": {"allowed_users": ["42"]}});
    core.db.set_setting(CONFIG_KEY, &saved).unwrap();
    assert_eq!(config(&core, 3).owners, ["42"]);
    assert!(
        config(&core, 3).server_mentions,
        "missing field defaults to on"
    );
    edit_state(&core, 3, |s| s.channel_id = Some(50));
    forget_bot(&core, 3);
    assert_eq!(config(&core, 3), BotConfig::default());
    assert_eq!(state(&core, 3).channel_id, None);
    assert_eq!(status(&core, 3).state, "off");
}

fn new_bot(core: &Core) -> Bot {
    bots::create(
        core,
        &BotInput {
            name: "ゆず".into(),
            model: "test/m".into(),
            ..Default::default()
        },
    )
    .unwrap()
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
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    edit_state(&core, bot.id, |s| s.channel_id = Some(50));
    assert_eq!(reply_channel(&core, bot.id), None, "nothing written yet");
    input(&core, &bot, "discord");
    assert_eq!(reply_channel(&core, bot.id), Id::new_checked(50));
    input(&core, &bot, "system");
    assert_eq!(
        reply_channel(&core, bot.id),
        Id::new_checked(50),
        "a task report keeps the conversation in Discord"
    );
    input(&core, &bot, "human");
    assert_eq!(reply_channel(&core, bot.id), None, "typed in the app");
}

#[tokio::test]
async fn a_discord_message_runs_in_the_bots_thread_with_its_origin() {
    let (core, _llm, _dir) = testutil::core(
        vec![
            ScriptedLlm::text("こんにちは"),
            ScriptedLlm::text(r#"{"ops":[]}"#),
        ],
        200_000,
    );
    let bot = new_bot(&core);
    let content = vec![
        Content::Text {
            text: "やあ".into(),
        },
        Content::Image {
            mime_type: "image/png".into(),
            data: "AAAA".into(),
        },
    ];
    bots::send_user_input(&core, bot.id, content, "discord").unwrap();
    eventually(|| {
        thread::load_live(&core, bot.thread_id)
            .unwrap()
            .1
            .iter()
            .any(|m| matches!(m, ioti_router::Message::Assistant { .. }))
    })
    .await;
    let rows = thread::events(&core, bot.thread_id, None, 10).unwrap();
    assert_eq!(rows[0].origin.as_deref(), Some("discord"));
    let thread::EventItem::Message {
        message: ioti_router::Message::User { content, .. },
    } = &rows[0].item
    else {
        panic!("{:?}", rows[0].item);
    };
    assert!(
        matches!(content[1], Content::Image { .. }),
        "the image is kept"
    );
    assert!(
        rows.iter().all(|r| r.origin.as_deref() != Some("system")),
        "no open form: moving to Discord adds no note (the bot is not told where its reply goes)"
    );
}

#[test]
fn messages_never_ping_and_invites_ask_for_the_minimal_permissions() {
    assert_eq!(
        invite_url(Id::new(123)),
        "https://discord.com/oauth2/authorize?client_id=123&scope=bot&permissions=117760"
    );
    let none = serde_json::to_value(AllowedMentions::default()).unwrap();
    assert_eq!(none["parse"], serde_json::json!([]));
}

#[test]
fn avatars_reach_discord_as_png_jpeg_or_gif() {
    assert_eq!(
        avatar_data(""),
        None,
        "initials stay as they are on Discord"
    );
    let png = "data:image/png;base64,AAAA";
    assert_eq!(avatar_data(png).as_deref(), Some(png));
    let mut webp = Vec::new();
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(
            &mut std::io::Cursor::new(&mut webp),
            image::ImageFormat::WebP,
        )
        .unwrap();
    let b64 = base64::engine::general_purpose::STANDARD;
    let uri = format!("data:image/webp;base64,{}", b64.encode(webp));
    let out = avatar_data(&uri).unwrap();
    let bytes = b64
        .decode(out.strip_prefix("data:image/png;base64,").unwrap())
        .unwrap();
    assert_eq!(
        image::guess_format(&bytes).unwrap(),
        image::ImageFormat::Png
    );
}

#[test]
fn a_command_mentioning_the_bot_in_a_server_is_still_a_command() {
    let me = Id::new_checked(ME);
    let m = message(
        1,
        OWNER,
        Some(3),
        &format!("<@{ME}> /compact the plan"),
        &[ME],
    );
    assert_eq!(
        crate::slash::builtin(&clean_text(&m, me)),
        Some((crate::slash::Builtin::Compact, "the plan"))
    );
    let m = message(2, OWNER, None, "/skill:greet hi", &[]);
    assert_eq!(
        crate::slash::builtin(&clean_text(&m, me)),
        None,
        "a skill goes to the conversation"
    );
}

/// A synchronous Tauri command runs on the main thread, outside tokio: `bot_updated` must not panic there.
#[tokio::test]
async fn bot_updated_from_a_thread_outside_the_runtime_does_not_panic() {
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    let (tx, _rx) = mpsc::unbounded_channel();
    let live = Arc::new(Live {
        bot_id: bot.id,
        http: Client::new("token".into()),
        cancel: CancellationToken::new(),
        status: Mutex::new(Status::default()),
        me: Mutex::new(None),
        typing: Mutex::new(None),
        send: tokio::sync::Mutex::new(()),
        greet: tokio::sync::Mutex::new(()),
        inbox: tx,
    });
    // The profile is already in sync, so the spawned task ends without calling Discord.
    let hash = sha2::Sha256::digest(format!("{}\0{}", bot.name, bot.avatar));
    let key: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    edit_state(&core, bot.id, |s| s.profile = Some(key));
    CONNS.lock().unwrap().insert(conn_key(&core, bot.id), live);
    let c = core.clone();
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        bot_updated(&c, bot.id);
        crate::bots::cancel(&c, bot.id);
    })
    .join()
    .expect("no panic outside the runtime");
    disconnect(&core, bot.id);
}

struct Say(&'static str);

impl DiscordHook for Say {
    fn on_message(&self, _bot_id: i64, msg: &HookMessage) -> HookResult {
        match msg.content.strip_prefix('!') {
            Some(_) => HookResult::Handled(Some(self.0.into())),
            None => HookResult::Pass,
        }
    }
}

/// A one-shot HTTP server standing in for Discord: returns the request bodies it received.
async fn fake_discord() -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !String::from_utf8_lossy(&buf).contains("\"content\"") {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "closed before the body");
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = r#"{"id":"1","channel_id":"50","author":{"id":"900","username":"b","discriminator":"0","avatar":null},"content":"","timestamp":"2026-11-26T10:00:00.000000+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        vec![String::from_utf8_lossy(&buf).into_owned()]
    });
    (addr, task)
}

#[tokio::test]
async fn a_message_the_hook_handled_is_answered_and_never_reaches_the_thread() {
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    edit(&core, CONFIG_KEY, bot.id, |c| *c = Some(cfg(true))).unwrap();
    set_hook(&core, Arc::new(Say("rolled 4")));
    let (addr, server) = fake_discord().await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let live = Arc::new(Live {
        bot_id: bot.id,
        http: Client::builder()
            .token("t".into())
            .proxy(addr, true)
            .ratelimiter(None)
            .build(),
        cancel: CancellationToken::new(),
        status: Mutex::new(Status::default()),
        me: Mutex::new(Id::new_checked(ME)),
        typing: Mutex::new(None),
        send: tokio::sync::Mutex::new(()),
        greet: tokio::sync::Mutex::new(()),
        inbox: tx,
    });
    let before = thread::events(&core, bot.thread_id, None, 100)
        .unwrap()
        .len();
    // The owner in a DM would be taken as input; the hook takes it first.
    let batch = vec![message(10, OWNER, None, "!dice 1d6", &[])];
    take(&core, &live, batch).await.unwrap();
    let requests = server.await.unwrap();
    assert!(requests[0].contains("rolled 4"), "{}", requests[0]);
    assert_eq!(
        thread::events(&core, bot.thread_id, None, 100)
            .unwrap()
            .len(),
        before,
        "no input, no turn, no thread rows"
    );
    assert_eq!(state(&core, bot.id).last_message_id, Some(10));
    assert_eq!(
        state(&core, bot.id).channel_id,
        None,
        "the reply channel does not move"
    );
}

#[test]
fn the_hook_does_not_see_bots_or_the_bot_itself_and_passes_leave_messages_alone() {
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    set_hook(&core, Arc::new(Say("x")));
    let me = Id::new_checked(ME);
    assert_eq!(
        hooked(
            &core,
            &BotConfig::default(),
            1,
            me,
            &message(1, ME, None, "!a", &[])
        ),
        None
    );
    assert_eq!(
        hooked(
            &core,
            &BotConfig::default(),
            1,
            me,
            &message(1, OWNER, None, "hi", &[])
        ),
        None
    );
    assert_eq!(
        hooked(
            &core,
            &BotConfig::default(),
            1,
            me,
            &message(1, 7, Some(3), "!a", &[])
        ),
        Some(Some("x".into()))
    );
}

fn public(mode: Mode) -> BotConfig {
    BotConfig {
        guilds: vec!["3".into()],
        default_mode: mode,
        ..cfg(true)
    }
}

fn channel() -> ChannelKey {
    ChannelKey {
        guild_id: Some(3),
        channel_id: 50,
    }
}

#[test]
fn a_public_server_sorts_messages_by_the_channels_mode() {
    let me = Id::new_checked(ME);
    let hi = message(1, 7, Some(3), "hi", &[]);
    let to_bot = message(1, 7, Some(3), "<@900> hi", &[ME]);
    let addressed = Route::Channel {
        channel: channel(),
        addressed: true,
    };
    let m = public(Mode::Mention);
    assert_eq!(route(&m, me, &hi, 0), Route::Ignore);
    assert_eq!(route(&m, me, &to_bot, 0), addressed);
    let l = public(Mode::Listen);
    assert_eq!(route(&l, me, &to_bot, 99), addressed);
    assert_eq!(
        route(&l, me, &hi, 30),
        Route::Ambient(channel()),
        "default 30%"
    );
    assert_eq!(
        route(&l, me, &hi, 29),
        Route::Channel {
            channel: channel(),
            addressed: false
        }
    );
    let o = public(Mode::Off);
    assert_eq!(route(&o, me, &to_bot, 0), Route::Ignore);
    // A channel's own mode and rate beat the defaults.
    let mut c = public(Mode::Mention);
    c.channels.insert(
        "50".into(),
        ChannelConfig {
            mode: Some(Mode::Listen),
            reply_rate: Some(100),
        },
    );
    assert_eq!(
        route(&c, me, &hi, 99),
        Route::Channel {
            channel: channel(),
            addressed: false
        }
    );
    // Another server stays as before.
    assert_eq!(
        route(&m, me, &message(1, 7, Some(4), "<@900>", &[ME]), 0),
        Route::Ignore
    );
}

#[test]
fn the_owner_in_a_public_server_goes_to_the_channel_and_calls_count() {
    let me = Id::new_checked(ME);
    let mut c = public(Mode::Mention);
    c.call_names = vec!["まなみ".into()];
    let addressed = Route::Channel {
        channel: channel(),
        addressed: true,
    };
    assert_eq!(
        route(&c, me, &message(1, OWNER, Some(3), "<@900> hi", &[ME]), 0),
        addressed
    );
    assert_eq!(
        route(
            &c,
            me,
            &message(1, 7, Some(3), "まなみちゃん、おはよう", &[]),
            0
        ),
        addressed
    );
    assert_eq!(
        route(&c, me, &message(1, 7, Some(3), "おはようまなみ", &[]), 0),
        Route::Ignore
    );
    // The owner's DM stays in the main conversation.
    assert_eq!(
        route(&c, me, &message(1, OWNER, None, "hi", &[]), 0),
        Route::Main
    );
}

#[test]
fn others_dms_need_member_dms() {
    let me = Id::new_checked(ME);
    let dm = message(1, 7, None, "hi", &[]);
    assert_eq!(route(&cfg(true), me, &dm, 0), Route::Ignore);
    let mut c = cfg(true);
    c.member_dms = true;
    assert_eq!(
        route(&c, me, &dm, 0),
        Route::Channel {
            channel: ChannelKey {
                guild_id: None,
                channel_id: 50
            },
            addressed: true
        }
    );
}

#[test]
fn blocked_users_are_ignored_even_the_owner_everywhere() {
    let me = Id::new_checked(ME);
    let mut c = public(Mode::Listen);
    c.member_dms = true;
    c.blocked_users = vec![" 7 ".into(), OWNER.to_string()];
    for (author, guild) in [(7, Some(3)), (7, None), (OWNER, None), (OWNER, Some(3))] {
        let m = message(1, author, guild, "<@900> hi", &[ME]);
        assert_eq!(route(&c, me, &m, 0), Route::Ignore);
    }
}

#[tokio::test]
async fn the_hook_sees_the_mode_but_not_blocked_users() {
    struct Seen(Mutex<Vec<(u64, Option<Mode>)>>);
    impl DiscordHook for Arc<Seen> {
        fn on_message(&self, _bot_id: i64, msg: &HookMessage) -> HookResult {
            self.0.lock().unwrap().push((msg.author_id, msg.mode));
            HookResult::Pass
        }
    }
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    let mut c = public(Mode::Off);
    c.blocked_users = vec!["7".into()];
    edit(&core, CONFIG_KEY, bot.id, |e| *e = Some(c.clone())).unwrap();
    let seen = Arc::new(Seen(Mutex::default()));
    set_hook(&core, Arc::new(seen.clone()));
    let (tx, _rx) = mpsc::unbounded_channel();
    let live = Arc::new(Live {
        bot_id: bot.id,
        http: Client::new("t".into()),
        cancel: CancellationToken::new(),
        status: Mutex::new(Status::default()),
        me: Mutex::new(Id::new_checked(ME)),
        typing: Mutex::new(None),
        send: tokio::sync::Mutex::new(()),
        greet: tokio::sync::Mutex::new(()),
        inbox: tx,
    });
    let batch = vec![
        message(10, 7, Some(3), "x", &[]),
        message(11, 8, Some(3), "x", &[]),
        message(12, 8, Some(4), "x", &[]),
    ];
    take(&core, &live, batch).await.unwrap();
    assert_eq!(
        *seen.0.lock().unwrap(),
        [(8, Some(Mode::Off)), (8, None)],
        "the blocked author never reaches the hook"
    );
}

#[test]
fn an_old_config_without_the_new_fields_reads_as_before() {
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    let saved = serde_json::json!({"3": {"allowed_users": ["42"], "server_mentions": false}});
    core.db.set_setting(CONFIG_KEY, &saved).unwrap();
    let c = config(&core, 3);
    assert_eq!(c.owners, ["42"]);
    assert!(!c.server_mentions);
    assert!(c.guilds.is_empty() && c.blocked_users.is_empty() && !c.member_dms);
    assert_eq!(c.default_mode, Mode::Mention);
    // It writes back under the old name.
    let out = serde_json::to_value(&c).unwrap();
    assert_eq!(out["allowed_users"], serde_json::json!(["42"]));
    let full: BotConfig = serde_json::from_value(serde_json::json!({
        "allowed_users": ["1"], "guilds": ["3"], "default_mode": "listen",
        "channels": {"50": {"mode": "off", "reply_rate": 10, "tier": "full", "image": true}},
        "call_names": ["a"], "member_dms": true, "blocked_users": ["9"]
    }))
    .unwrap();
    assert_eq!(full.channels["50"].mode, Some(Mode::Off));
    // `tier` and `image` of before U1 are read and dropped (design-thread-unification 4.2).
    assert_eq!(full.channels["50"].reply_rate, Some(10));
}
