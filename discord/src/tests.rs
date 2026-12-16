use ioti_router::{Catalog, ScriptedLlm};

use super::*;
use ioti_core::platform::{HookResult, InputHook};
use ioti_core::slash::Builtin;
use ioti_core::thread;
use twilight_model::application::command::CommandOptionType;
use twilight_model::application::interaction::Interaction;

const ME: u64 = 900;
const OWNER: u64 = 100;

/// The host's connections of a test: one per conversation, named ゆず, without an image.
struct Bots;

impl Connections for Bots {
    fn ids(&self, core: &Core) -> anyhow::Result<Vec<i64>> {
        core.conversations()
    }
    fn profile(&self, _: &Core, _: i64) -> anyhow::Result<Profile> {
        Ok(Profile {
            name: "ゆず".into(),
            avatar: String::new(),
        })
    }
}

/// A Core with Discord's schema, Discord's entrance registered, and conversations whose connection is their thread
/// (`testutil::Fixed`).
fn core() -> (Arc<Core>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::open_in_memory_with(
        dir.path().to_path_buf(),
        Arc::new(ScriptedLlm::new([])),
        Arc::new(Catalog::from_models(vec![])),
        &[&SCHEMA],
    )
    .unwrap();
    let setup = ioti_core::agent::testutil::turn_setup(dir.path());
    core.set_setup(Arc::new(ioti_core::agent::testutil::Fixed(setup)))
        .unwrap();
    register(&core, Arc::new(Bots));
    (core, dir)
}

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
fn the_bots_own_mention_is_dropped_from_the_text() {
    let m = message(1, OWNER, Some(3), "<@900> 今日の予定は？ <@!900>", &[ME]);
    assert_eq!(clean_text(&m, Id::new_checked(ME)), "今日の予定は？");
}

/// What core gets: the text without the bot's mention, whether it mentions or replies to the bot, the name shown,
/// the roles with `@everyone`, and an address of the bot's connection.
#[test]
fn a_message_reaches_core_as_an_incoming() {
    let me = Id::new_checked(ME);
    let mut m = message(7, OWNER, Some(3), "<@900> hi", &[ME]);
    let mut json = serde_json::to_value(&m).unwrap();
    json["member"] = serde_json::json!({"roles": ["61", "62"], "nick": "あるく", "joined_at": null, "deaf": false, "mute": false, "flags": 0});
    json["author"]["global_name"] = "Arx".into();
    m = serde_json::from_value(json).unwrap();
    let i = incoming(4, me, &m, 12);
    assert_eq!(i.text, "hi");
    assert!(i.mentioned && !i.reply_to_bot);
    assert_eq!(i.author.name, "あるく");
    assert_eq!(i.author.speaker, 12);
    assert_eq!(i.author.roles, [61, 62, 3]);
    assert_eq!(i.channel.group.as_deref(), Some("3"));
    assert_eq!(i.channel.address, "4/50");
    assert_eq!(i.id, "7");

    let mut reply = serde_json::to_value(message(8, OWNER, None, "yes", &[])).unwrap();
    reply["referenced_message"] =
        serde_json::to_value(message(5, ME, None, "a question", &[])).unwrap();
    reply["type"] = 19.into();
    let reply: DMessage = serde_json::from_value(reply).unwrap();
    let i = incoming(4, me, &reply, 0);
    assert!(i.reply_to_bot && !i.mentioned, "a reply to the bot");
    assert!(i.author.roles.is_empty(), "no roles in a DM");
    assert_eq!(i.author.name, "u");
    assert!(passes(&reply, me));
}

#[test]
fn bots_the_bot_itself_and_other_kinds_never_reach_core() {
    let me = Id::new_checked(ME);
    assert!(passes(&message(1, OWNER, None, "hi", &[]), me));
    assert!(!passes(&message(1, ME, None, "hi", &[]), me), "itself");
    let mut bot = serde_json::to_value(message(1, 7, None, "hi", &[])).unwrap();
    bot["author"]["bot"] = true.into();
    assert!(!passes(&serde_json::from_value(bot).unwrap(), me));
    let mut pin = serde_json::to_value(message(1, 7, None, "", &[])).unwrap();
    pin["type"] = 6.into();
    assert!(
        !passes(&serde_json::from_value(pin).unwrap(), me),
        "a pin notice"
    );
}

#[test]
fn config_defaults_and_entries_per_bot() {
    let (core, _dir) = core();
    assert_eq!(config(&core, 3), BotConfig::default());
    assert!(BotConfig::default().server_mentions);
    let saved = serde_json::json!({"3": {"allowed_users": ["42"]}});
    core.db.set_setting(CONFIG_KEY, &saved).unwrap();
    assert_eq!(config(&core, 3).owners, ["42"]);
    assert!(
        config(&core, 3).server_mentions,
        "missing field defaults to on"
    );
    edit_state(&core, 3, |s| s.last_message_id = Some(50));
    platform::bot_removed(&core, 3);
    assert_eq!(config(&core, 3), BotConfig::default());
    assert_eq!(state(&core, 3).last_message_id, None);
    assert_eq!(status(&core, 3).state, "off");
}

/// The settings as core reads them keep their meaning.
#[test]
fn the_config_is_the_audience_core_sorts_by() {
    let c: BotConfig = serde_json::from_value(serde_json::json!({
        "allowed_users": ["1"], "server_mentions": false, "guilds": ["3"], "default_mode": "listen",
        "channels": {"50": {"mode": "off", "reply_rate": 10}}, "call_names": ["a"], "member_dms": true,
        "blocked_users": ["9"]
    }))
    .unwrap();
    let a = c.audience();
    assert_eq!(a.owners, ["1"]);
    assert!(!a.owner_mentions && a.member_dms);
    assert_eq!(a.public_groups, ["3"]);
    assert_eq!(a.default_mode, Mode::Listen);
    assert_eq!(
        a.channels["50"],
        ChannelRule {
            mode: Some(Mode::Off),
            reply_rate: Some(10)
        }
    );
    assert_eq!(a.call_names, ["a"]);
    assert_eq!(a.blocked, ["9"]);
}

/// MESSAGE_CONTENT is asked for only when something reads messages not aimed at the bot: a `listen` channel of a
/// public server, or call names.
#[test]
fn message_content_only_for_listen_channels_or_call_names() {
    let reads = |v: serde_json::Value| {
        let c: BotConfig = serde_json::from_value(v).unwrap();
        intents(&c).contains(Intents::MESSAGE_CONTENT)
    };
    assert!(
        !reads(serde_json::json!({"allowed_users": ["1"]})),
        "today's settings"
    );
    assert!(!reads(
        serde_json::json!({"guilds": ["3"], "default_mode": "mention"})
    ));
    assert!(reads(
        serde_json::json!({"guilds": ["3"], "default_mode": "listen"})
    ));
    assert!(reads(serde_json::json!({
        "guilds": ["3"], "channels": {"50": {"mode": "listen"}}
    })));
    assert!(
        !reads(serde_json::json!({"default_mode": "listen"})),
        "no public server: nothing listens"
    );
    assert!(reads(serde_json::json!({"call_names": ["まなみ"]})));
    assert!(!reads(serde_json::json!({"call_names": [" "]})));
    let base = intents(&BotConfig::default());
    assert_eq!(
        base,
        Intents::DIRECT_MESSAGES | Intents::GUILD_MESSAGES | Intents::GUILDS
    );
}

/// With `role` the entrance asks for MESSAGE_CONTENT whatever else is set, and hands the role id to core; a role
/// that is no number is none.
#[test]
fn a_role_always_reads_message_content_and_goes_to_core() {
    let c: BotConfig =
        serde_json::from_value(serde_json::json!({"role": "1066469915458011198"})).unwrap();
    assert!(intents(&c).contains(Intents::MESSAGE_CONTENT));
    assert_eq!(c.audience().role, Some(1066469915458011198));
    let bad = BotConfig {
        role: Some("x".into()),
        ..Default::default()
    };
    assert_eq!(bad.audience().role, None);
    assert!(!intents(&bad).contains(Intents::MESSAGE_CONTENT));
    // The author of a server message holds the role it carries; only they are written in the speaker table.
    let mut m = incoming(
        4,
        Id::new_checked(ME),
        &message(7, 5, Some(3), "hi", &[]),
        0,
    );
    assert!(!heard(&c, &m));
    m.author.roles = vec![1066469915458011198, 3];
    assert!(heard(&c, &m));
    assert!(!m.replayed);
}

/// A bot: connection `id`, whose main conversation is thread `id`.
struct Bot {
    id: i64,
    thread_id: i64,
    name: String,
    avatar: String,
}

fn new_bot(core: &Core) -> Bot {
    let id = thread::create(core, None).unwrap();
    Bot {
        id,
        thread_id: id,
        name: "ゆず".into(),
        avatar: String::new(),
    }
}

/// The channel the main conversation answered in before core kept it moves there once.
#[test]
fn the_old_reply_channel_moves_to_core_once() {
    let (core, _dir) = core();
    let bot = new_bot(&core);
    edit_state(&core, bot.id, |s| {
        s.channel_id = Some(50);
        s.last_message_id = Some(9);
    });
    register(&core, Arc::new(Bots));
    let want = platform::ReplyTo {
        platform: NAME.into(),
        channel: format!("{}/50", bot.id),
    };
    assert_eq!(platform::main_reply_to(&core, bot.id), Some(want.clone()));
    assert_eq!(state(&core, bot.id).channel_id, None);
    assert_eq!(state(&core, bot.id).last_message_id, Some(9));
    let newer = platform::ReplyTo {
        platform: NAME.into(),
        channel: format!("{}/60", bot.id),
    };
    platform::set_main_reply_to(&core, bot.id, Some(newer.clone()));
    register(&core, Arc::new(Bots));
    assert_eq!(platform::main_reply_to(&core, bot.id), Some(newer));
}

#[test]
fn messages_never_ping_and_invites_ask_for_the_minimal_permissions() {
    assert_eq!(
        invite_url(Id::new(123)),
        "https://discord.com/oauth2/authorize?client_id=123&scope=bot%20applications.commands&permissions=117760"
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
        ioti_core::slash::builtin(&clean_text(&m, me)),
        Some((ioti_core::slash::Builtin::Compact, "the plan"))
    );
    let m = message(2, OWNER, None, "/skill:greet hi", &[]);
    assert_eq!(
        ioti_core::slash::builtin(&clean_text(&m, me)),
        None,
        "a skill goes to the conversation"
    );
}

fn live(bot_id: i64, http: Client) -> Arc<Live> {
    let (tx, _rx) = mpsc::unbounded_channel();
    Arc::new(Live {
        bot_id,
        http,
        cancel: CancellationToken::new(),
        status: Mutex::new(Status::default()),
        me: Mutex::new(Id::new_checked(ME)),
        guilds: Mutex::default(),
        typing: Mutex::default(),
        channels: tokio::sync::Mutex::default(),
        send: tokio::sync::Mutex::new(()),
        greet: tokio::sync::Mutex::new(()),
        inbox: tx,
    })
}

/// A synchronous Tauri command runs on the main thread, outside tokio: `bot_updated` must not panic there.
#[tokio::test]
async fn bot_updated_from_a_thread_outside_the_runtime_does_not_panic() {
    let (core, _dir) = core();
    let bot = new_bot(&core);
    // The profile is already in sync, so the spawned task ends without calling Discord.
    let hash = sha2::Sha256::digest(format!("{}\0{}", bot.name, bot.avatar));
    let key: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    edit_state(&core, bot.id, |s| s.profile = Some(key));
    let l = live(bot.id, Client::new("token".into()));
    CONNS.lock().unwrap().insert(conn_key(&core, bot.id), l);
    let c = core.clone();
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        bot_updated(&c, bot.id);
        let _ = ioti_core::turns::cancel(&c, bot.id);
    })
    .join()
    .expect("no panic outside the runtime");
    disconnect(&core, bot.id);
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

/// Through Discord: the hook's answer is sent to the channel, nothing reaches the thread, the message is not passed
/// again after a reconnect, and its author is in the speaker table.
#[tokio::test]
async fn a_message_the_hook_handled_is_answered_and_never_reaches_the_thread() {
    let (core, _dir) = core();
    let bot = new_bot(&core);
    edit(&core, CONFIG_KEY, bot.id, |c| *c = Some(cfg(true))).unwrap();
    platform::set_hook(&core, Arc::new(Say("rolled 4")));
    let (addr, server) = fake_discord().await;
    let l = live(
        bot.id,
        Client::builder()
            .token("t".into())
            .proxy(addr, true)
            .ratelimiter(None)
            .build(),
    );
    CONNS
        .lock()
        .unwrap()
        .insert(conn_key(&core, bot.id), l.clone());
    let before = thread::events(&core, bot.thread_id, None, 100)
        .unwrap()
        .len();
    // The owner in a DM would be taken as input; the hook takes it first.
    let batch = vec![message(10, OWNER, None, "!dice 1d6", &[])];
    take(&core, &l, batch, false).await.unwrap();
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
        platform::main_reply_to(&core, bot.id),
        None,
        "the reply channel does not move"
    );
    assert_eq!(speakers::speaker_name(&core, 1).as_deref(), Some("u"));
    disconnect(&core, bot.id);
}

/// Only people a conversation can hear go in the speaker table: not the others of a server that is not public.
#[tokio::test]
async fn only_people_a_conversation_hears_are_registered() {
    let (core, _dir) = core();
    let bot = new_bot(&core);
    let c = BotConfig {
        guilds: vec!["3".into()],
        ..cfg(true)
    };
    edit(&core, CONFIG_KEY, bot.id, |e| *e = Some(c)).unwrap();
    let l = live(bot.id, Client::new("t".into()));
    // Known already, so Discord is not asked.
    l.channels
        .lock()
        .await
        .insert(Id::new(50), ChannelInfo::default());
    let batch = vec![
        message(10, 7, Some(4), "chatter elsewhere", &[]),
        message(11, 8, Some(3), "in the public server", &[]),
        message(12, 9, Some(4), "<@900> to the bot", &[ME]),
    ];
    take(&core, &l, batch, false).await.unwrap();
    let ids: Vec<String> = core
        .db
        .with(|c| {
            Ok(c.prepare("SELECT external_id FROM speakers ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .unwrap();
    assert_eq!(ids, ["8", "9"]);
    assert_eq!(state(&core, bot.id).last_message_id, Some(12));
}

#[test]
fn an_old_config_without_the_new_fields_reads_as_before() {
    let (core, _dir) = core();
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

/// The kind of a role sees the roles of the turn's speakers: grouped by speaker for the tools, once each for the
/// memory, none without speakers.
#[test]
fn the_roles_of_the_turns_speakers_are_its_role_scopes() {
    use ioti_core::scopes::{ScopeKind, Use};
    let (core, _dir) = core();
    roles::seen(&core, 7, &[61, 3]);
    roles::seen(&core, 9, &[3]);
    let turn = |speakers| ioti_core::tools::Turn {
        thread_id: 1,
        channel: None,
        speakers,
    };
    let k = roles::RoleScope;
    let tools: Vec<(i64, Option<i64>)> = (k.visible(&core, &turn(&[7, 9]), Use::Tools).unwrap())
        .into_iter()
        .map(|v| (v.id, v.group))
        .collect();
    assert_eq!(tools, [(61, Some(7)), (3, Some(7)), (3, Some(9))]);
    let memory: Vec<i64> = (k.visible(&core, &turn(&[7, 9]), Use::Memory).unwrap())
        .into_iter()
        .map(|v| v.id)
        .collect();
    assert_eq!(memory, [61, 3]);
    assert!(k.visible(&core, &turn(&[]), Use::Tools).unwrap().is_empty());
    assert!(core.scopes.get(roles::KIND).is_some(), "registered");
}

/// A snowflake made `ago_ms` before now, the `n`th of that millisecond.
fn snowflake(ago_ms: i64, n: u64) -> u64 {
    (((now_ms() - ago_ms - 1_420_070_400_000) as u64) << 22) + n
}

fn in_channel(id: u64, channel: u64, content: &str) -> DMessage {
    let mut m = serde_json::to_value(message(id, 7, None, content, &[])).unwrap();
    m["channel_id"] = channel.to_string().into();
    serde_json::from_value(m).unwrap()
}

/// Each channel keeps the newest message passed from it: a message read again after a reconnect in one channel is
/// passed when it is newer than that channel's own mark, though older than another channel's; marks older than the
/// catch-up's reach go.
#[tokio::test]
async fn each_channel_keeps_its_own_mark() {
    let (core, _dir) = core();
    let bot = new_bot(&core);
    edit(&core, CONFIG_KEY, bot.id, |c| *c = Some(cfg(true))).unwrap();
    let l = live(bot.id, Client::new("t".into()));
    let (a, b) = (snowflake(60_000, 0), snowflake(1_000, 0));
    let old = snowflake(CATCH_UP_MAX_AGE_MS + 60_000, 0);
    take(&core, &l, vec![in_channel(old, 70, "x")], false)
        .await
        .unwrap();
    take(
        &core,
        &l,
        vec![in_channel(a, 50, "x"), in_channel(b, 60, "x")],
        false,
    )
    .await
    .unwrap();
    let st = state(&core, bot.id);
    assert_eq!(st.last_message_id, Some(b));
    let marks: HashMap<String, u64> = (st.channels.iter())
        .map(|(c, m)| (c.clone(), m.last_message_id))
        .collect();
    assert_eq!(marks, HashMap::from([("50".into(), a), ("60".into(), b)]));
    // Written in channel 50 after `a`, before `b`: read again there, it is new.
    let between = snowflake(30_000, 0);
    take(
        &core,
        &l,
        vec![in_channel(between, 50, "x"), in_channel(a, 50, "x")],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        state(&core, bot.id).channels["50"].last_message_id,
        between,
        "passed once, the old one dropped"
    );
}

/// A reply to a message refers to it, and cannot fail on a message deleted meanwhile.
#[tokio::test]
async fn a_reply_carries_its_message_reference() {
    let (core, _dir) = core();
    let bot = new_bot(&core);
    let (addr, server) = fake_discord().await;
    let l = live(
        bot.id,
        Client::builder()
            .token("t".into())
            .proxy(addr, true)
            .ratelimiter(None)
            .build(),
    );
    CONNS
        .lock()
        .unwrap()
        .insert(conn_key(&core, bot.id), l.clone());
    let to = Address {
        channel: address(bot.id, 50),
        reply_to: Some("77".into()),
    };
    let out = Outgoing {
        text: "hi".into(),
        files: Vec::new(),
        tool_calls: Vec::new(),
    };
    let p = platform::get(&core, NAME).unwrap();
    p.send(bot.id, &to, out).await.unwrap();
    let body = server.await.unwrap().remove(0);
    assert!(body.contains(r#""message_id":"77""#), "{body}");
    assert!(body.contains(r#""fail_if_not_exists":false"#), "{body}");
    disconnect(&core, bot.id);
}

// ---- slash commands ---------------------------------------------------------------------------------------

/// An application command interaction as the gateway sends it, from `user` in channel 50 (of server 3, or a DM).
fn interaction_json(
    user: u64,
    guild: Option<(u64, &[u64])>,
    name: &str,
    options: serde_json::Value,
) -> Interaction {
    let u = serde_json::json!({"id": user.to_string(), "username": "u", "discriminator": "0", "avatar": null});
    let mut i = serde_json::json!({
        "id": "1",
        "application_id": "900",
        "token": "tok",
        "version": 1,
        "type": 2,
        "app_permissions": "0",
        "entitlements": [],
        "attachment_size_limit": 0,
        "authorizing_integration_owners": {},
        "channel": {"id": "50", "type": if guild.is_some() { 0 } else { 1 }, "name": "general"},
        "data": {"id": "5", "name": name, "type": 1, "options": options},
    });
    match guild {
        Some((g, roles)) => {
            i["guild_id"] = g.to_string().into();
            i["member"] = serde_json::json!({
                "user": u, "roles": roles.iter().map(u64::to_string).collect::<Vec<_>>(),
                "joined_at": "2026-01-01T00:00:00.000000+00:00", "deaf": false, "mute": false,
                "flags": 0, "permissions": "0",
            });
        }
        None => i["user"] = u,
    }
    serde_json::from_value(i).unwrap()
}

const ROLE: u64 = 77;

fn role_cfg() -> BotConfig {
    BotConfig {
        role: Some(ROLE.to_string()),
        // An owner has no say in a bot with a role.
        owners: vec![OWNER.to_string()],
        ..Default::default()
    }
}

/// What `plan` lets run: Some(answer) after running it.
async fn answer(
    core: &Arc<Core>,
    cfg: &BotConfig,
    i: &Interaction,
    roles: &[i64],
) -> Option<String> {
    match commands::plan(core, cfg, 1, i, roles) {
        commands::Plan::Run(run) => Some(commands::execute(core, 1, run).await.0),
        _ => None,
    }
}

#[test]
fn the_builtin_commands_are_registered() {
    let (core, _dir) = core();
    let defs = commands::definitions(&core);
    let names: Vec<_> = defs.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["tool", "compact", "memory"]);
    let memory = &defs[2];
    assert_eq!(memory.options.len(), 1);
    assert_eq!(memory.options[0].name, "sync");
    assert_eq!(memory.options[0].kind, CommandOptionType::SubCommand);
    assert_eq!(defs[0].options[0].name, "args");
    assert_eq!(defs[1].options[0].name, "focus");
    // Discord's rules: names are lowercase, descriptions 1 to 100 characters.
    for c in &defs {
        assert!(c.name.chars().all(|ch| ch.is_ascii_lowercase()));
        assert!(
            (1..=100).contains(&c.description.chars().count()),
            "{}",
            c.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_roles_holders_run_a_command_in_a_server_or_a_dm() {
    let (core, _dir) = core();
    let cfg = role_cfg();
    let ask = |user, guild: Option<(u64, &[u64])>| {
        interaction_json(user, guild, "compact", serde_json::json!([]))
    };
    // A server: the member's roles come with the interaction.
    let held = ask(7, Some((3, &[ROLE])));
    assert_eq!(commands::member_roles(&held), Some(vec![ROLE as i64, 3]));
    let text = answer(&core, &cfg, &held, &commands::member_roles(&held).unwrap()).await;
    assert!(text.is_some_and(|t| !t.is_empty()));
    let without = ask(7, Some((3, &[5])));
    let roles = commands::member_roles(&without).unwrap();
    assert!(matches!(
        commands::plan(&core, &cfg, 1, &without, &roles),
        commands::Plan::Refuse
    ));
    // The owner of a bot with a role is no more than anyone else.
    let owner = ask(OWNER, Some((3, &[])));
    let roles = commands::member_roles(&owner).unwrap();
    assert!(matches!(
        commands::plan(&core, &cfg, 1, &owner, &roles),
        commands::Plan::Refuse
    ));
    // A DM carries no member: its roles are looked up (`dm_roles`).
    let dm = ask(7, None);
    assert_eq!(commands::member_roles(&dm), None);
    assert!(answer(&core, &cfg, &dm, &[ROLE as i64, 3]).await.is_some());
    assert!(answer(&core, &cfg, &dm, &[]).await.is_none());
    // A blocked member stays blocked.
    let mut blocked = role_cfg();
    blocked.blocked_users = vec!["7".into()];
    assert!(
        answer(&core, &blocked, &held, &[ROLE as i64])
            .await
            .is_none()
    );
}

/// Each channel's command runs on its own conversation, a DM's on the user's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_runs_in_the_conversation_of_its_channel() {
    let (core, _dir) = core();
    let cfg = role_cfg();
    let i = interaction_json(7, Some((3, &[ROLE])), "tool", serde_json::json!([]));
    let commands::Plan::Run(run) = commands::plan(&core, &cfg, 1, &i, &[ROLE as i64]) else {
        panic!("refused");
    };
    assert_eq!(run.channel.address, "1/50");
    assert_eq!(run.channel.group.as_deref(), Some("3"));
    assert_eq!(run.channel.name, "#general");
    assert!(!run.main);
    let (text, _) = commands::execute(&core, 1, run).await;
    assert!(!text.starts_with("/tool:"), "{text}");
    let dm = interaction_json(7, None, "tool", serde_json::json!([]));
    let commands::Plan::Run(run) = commands::plan(&core, &cfg, 1, &dm, &[ROLE as i64]) else {
        panic!("refused");
    };
    assert_eq!((run.channel.group.as_deref(), run.main), (None, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_sync_compact_and_tool_arguments_reach_the_builtin() {
    let (core, _dir) = core();
    let cfg = role_cfg();
    let roles = [ROLE as i64];
    let plan = |name: &str, options| {
        let i = interaction_json(7, Some((3, &[ROLE])), name, options);
        match commands::plan(&core, &cfg, 1, &i, &roles) {
            commands::Plan::Run(r) => r,
            _ => panic!("refused"),
        }
    };
    let sync = serde_json::json!([{"name": "sync", "type": 1, "options": []}]);
    assert!(matches!(
        plan("memory", sync).what,
        commands::What::Builtin(Builtin::MemorySync, _)
    ));
    let tool = serde_json::json!([{"name": "args", "type": 3, "value": "add web_fetch"}]);
    match plan("tool", tool).what {
        commands::What::Builtin(Builtin::Tool, a) => assert_eq!(a, "add web_fetch"),
        _ => panic!(),
    }
    let focus = serde_json::json!([{"name": "focus", "type": 3, "value": "the plan"}]);
    match plan("compact", focus).what {
        commands::What::Builtin(Builtin::Compact, a) => assert_eq!(a, "the plan"),
        _ => panic!(),
    }
    // `/memory` without `sync` is nothing.
    let i = interaction_json(7, Some((3, &[ROLE])), "memory", serde_json::json!([]));
    assert!(matches!(
        commands::plan(&core, &cfg, 1, &i, &roles),
        commands::Plan::Unknown
    ));
}

/// A bot without a role: its owners only, and the owner's DM is the main conversation.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_role_only_the_owner_runs_a_command() {
    let (core, _dir) = core();
    let cfg = cfg(true);
    let dm = |user| interaction_json(user, None, "tool", serde_json::json!([]));
    let commands::Plan::Run(run) = commands::plan(&core, &cfg, 1, &dm(OWNER), &[]) else {
        panic!("refused");
    };
    assert!(run.main);
    assert!(matches!(
        commands::plan(&core, &cfg, 1, &dm(8), &[]),
        commands::Plan::Refuse
    ));
    let server = interaction_json(OWNER, Some((3, &[])), "tool", serde_json::json!([]));
    let roles = commands::member_roles(&server).unwrap();
    let commands::Plan::Run(run) = commands::plan(&core, &cfg, 1, &server, &roles) else {
        panic!("refused");
    };
    assert!(!run.main);
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::type_complexity)]
async fn a_host_command_is_registered_with_the_builtins_and_checked_like_them() {
    let (core, _dir) = core();
    // The calls the host's command got: thread, user, options.
    type Calls = Vec<(i64, String, HashMap<String, String>)>;
    let seen: Arc<Mutex<Calls>> = Arc::default();
    let log = seen.clone();
    let model = HostCommand {
        name: "model".into(),
        description: "Pick the model".into(),
        options: vec![HostOption {
            name: "name".into(),
            description: "Which".into(),
            required: true,
            choices: vec![
                ("Fast".into(), "fast".into()),
                ("Deep".into(), "deep".into()),
            ],
            ..Default::default()
        }],
        run: Arc::new(move |call: HostCall| {
            log.lock()
                .unwrap()
                .push((call.thread_id, call.user_id.clone(), call.options.clone()));
            Box::pin(async move { Ok(format!("model: {}", call.options["name"])) })
        }),
    };
    add_command(&core, model.clone()).unwrap();
    assert!(
        add_command(
            &core,
            HostCommand {
                name: "tool".into(),
                ..model
            }
        )
        .is_err()
    );
    let defs = commands::definitions(&core);
    let names: Vec<_> = defs.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["tool", "compact", "memory", "model"]);
    let opt = &defs[3].options[0];
    assert_eq!(
        (
            opt.name.as_str(),
            opt.required,
            opt.choices.as_ref().map(Vec::len)
        ),
        ("name", Some(true), Some(2))
    );

    let cfg = role_cfg();
    let options = serde_json::json!([{"name": "name", "type": 3, "value": "deep"}]);
    let held = interaction_json(7, Some((3, &[ROLE])), "model", options.clone());
    let roles = commands::member_roles(&held).unwrap();
    assert_eq!(
        answer(&core, &cfg, &held, &roles).await.as_deref(),
        Some("model: deep")
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, "7");
        assert_eq!(seen[0].2["name"], "deep");
    }
    // The same check: nobody without the role reaches it.
    let outsider = interaction_json(8, Some((3, &[5])), "model", options);
    let roles = commands::member_roles(&outsider).unwrap();
    assert!(answer(&core, &cfg, &outsider, &roles).await.is_none());
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// A channel's default tool list holds conversation_search beside memory_search.
#[test]
fn the_default_list_has_conversation_search() {
    assert!(super::CHANNEL_DEFAULT.contains(&"conversation_search"));
    assert!(super::CHANNEL_DEFAULT.contains(&"memory_search"));
}

// ---- host commands: typed options, REST, buttons, channel settings -----------------------------------------

/// A server standing in for Discord that answers every request: records "METHOD path body" and replies with
/// `reply(path)` as JSON. Runs until the test ends.
async fn fake_api(reply: fn(&str) -> String) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = log.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let want = (head.lines())
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0usize);
                    if body.len() >= want {
                        break (head.to_string(), body.to_string());
                    }
                };
                let mut first = head.lines().next().unwrap().split(' ');
                let (method, path) = (first.next().unwrap(), first.next().unwrap());
                seen.lock().unwrap().push(format!("{method} {path} {body}"));
                let out = reply(path);
                let status = if out.is_empty() {
                    "204 No Content"
                } else {
                    "200 OK"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
                    out.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            });
        }
    });
    (addr, log)
}

fn api_reply(path: &str) -> String {
    let user = r#"{"id":"7","username":"u","discriminator":"0","avatar":null,"global_name":"Uu"}"#;
    let msg = |id: u64, content: &str| {
        format!(
            r#"{{"id":"{id}","channel_id":"50","author":{user},"content":"{content}","timestamp":"2026-11-26T10:00:00.000000+00:00","edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false,"type":0}}"#
        )
    };
    let member = |id: u64, roles: &str| {
        format!(
            r#"{{"user":{{"id":"{id}","username":"u{id}","discriminator":"0","avatar":null,"bot":{}}},"nick":null,"roles":[{roles}],"joined_at":"2020-01-01T00:00:00.000000+00:00","deaf":false,"mute":false,"flags":0}}"#,
            id == 8
        )
    };
    let guild = |id: u64| {
        format!(
            r#"{{"id":"{id}","name":"g{id}","icon":null,"owner":false,"permissions":"0","features":[]}}"#
        )
    };
    if path.contains("/guilds?") {
        let ids: Vec<u64> = if path.contains("after=") {
            vec![1000]
        } else {
            (1..=200).collect()
        };
        let all: Vec<String> = ids.into_iter().map(guild).collect();
        format!("[{}]", all.join(","))
    } else if path.ends_with("/guilds/3/channels") {
        r#"[{"id":"40","type":4,"name":"cat","position":0},{"id":"50","type":0,"name":"general","position":1,"parent_id":"40"},{"id":"60","type":2,"name":"voice","position":2}]"#.into()
    } else if path.contains("/roles/") {
        String::new()
    } else if path.contains("/members?") {
        format!("[{},{}]", member(7, r#""11","12""#), member(8, ""))
    } else if path.contains("/members/") {
        member(7, r#""11""#)
    } else if path.ends_with("/messages") {
        msg(31, "sent")
    } else if path.contains("/messages?") {
        format!("[{},{}]", msg(22, "newer"), msg(21, "older"))
    } else if path.contains("/messages/") {
        msg(31, "edited")
    } else {
        String::new()
    }
}

/// A connected bot (id 1) whose Discord is `fake_api`.
async fn with_api(core: &Arc<Core>) -> (Arc<Live>, Arc<Mutex<Vec<String>>>) {
    let (addr, log) = fake_api(api_reply).await;
    let l = live(
        1,
        Client::builder()
            .token("t".into())
            .proxy(addr, true)
            .ratelimiter(None)
            .build(),
    );
    CONNS.lock().unwrap().insert(conn_key(core, 1), l.clone());
    (l, log)
}

#[tokio::test]
async fn tool_lines_are_sent_in_order_before_the_answer() {
    let (core, _dir) = core();
    let (live, log) = with_api(&core).await;
    let out = Outgoing {
        text: "answer".into(),
        files: Vec::new(),
        tool_calls: vec![
            platform::ToolCall {
                name: "first".into(),
                arguments: serde_json::json!({"n": 1}),
            },
            platform::ToolCall {
                name: "second".into(),
                arguments: serde_json::json!({"n": 2}),
            },
        ],
    };
    send_reply(&live, &Target::new(Id::new(50)), out, Lang::Ja)
        .await
        .unwrap();
    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let contents: Vec<String> = requests
        .iter()
        .map(|request| {
            let body = request.splitn(3, ' ').nth(2).unwrap();
            serde_json::from_str::<serde_json::Value>(body).unwrap()["content"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        contents,
        [
            "> -# ツール first を使ったよ (引数: {\"n\":1})",
            "> -# ツール second を使ったよ (引数: {\"n\":2})",
            "answer",
        ]
    );
    drop(requests);
    disconnect(&core, 1);
}

#[test]
fn typed_options_are_registered_and_arrive_as_text() {
    let (core, _dir) = core();
    let opt = |name: &str, kind| HostOption {
        name: name.into(),
        description: "d".into(),
        kind,
        min: Some(1),
        max: Some(60),
        ..Default::default()
    };
    let run: Arc<dyn Fn(HostCall) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync> =
        Arc::new(|_| Box::pin(async { Ok(String::new()) }));
    add_command(
        &core,
        HostCommand {
            name: "typed".into(),
            description: "d".into(),
            options: vec![
                opt("who", OptionKind::User),
                opt("minutes", OptionKind::Integer),
                opt("where", OptionKind::Channel),
            ],
            run,
        },
    )
    .unwrap();
    let defs = commands::definitions(&core);
    let o = &defs[3].options;
    assert_eq!(o[0].kind, CommandOptionType::User);
    assert_eq!(o[1].kind, CommandOptionType::Integer);
    assert_eq!(o[2].kind, CommandOptionType::Channel);
    assert!(o[1].min_value.is_some() && o[1].max_value.is_some());
    assert!(o[0].min_value.is_none());

    let options = serde_json::json!([
        {"name": "who", "type": 6, "value": "7"},
        {"name": "minutes", "type": 4, "value": 15},
        {"name": "where", "type": 7, "value": "50"},
    ]);
    let i = interaction_json(7, Some((3, &[ROLE])), "typed", options);
    let roles = commands::member_roles(&i).unwrap();
    let commands::Plan::Run(run) = commands::plan(&core, &role_cfg(), 1, &i, &roles) else {
        panic!("not run");
    };
    let commands::What::Host(_, got) = run.what else {
        panic!("not a host command");
    };
    assert_eq!(got["who"], "7");
    assert_eq!(got["minutes"], "15");
    assert_eq!(got["where"], "50");
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_lists_members_and_reads_one_members_roles() {
    let (core, _dir) = core();
    let (_l, log) = with_api(&core).await;
    let r = rest(&core, 1);
    let all = r.members("3", 5000, Some("6")).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[0].user_id.as_str(), all[0].name.as_str(), all[0].is_bot),
        ("7", "u7", false)
    );
    assert_eq!(all[0].roles, ["11", "12"]);
    assert!(all[1].is_bot && all[1].roles.is_empty());
    let one = r.member("3", "7").await.unwrap();
    assert_eq!(one.roles, ["11"]);
    assert!(r.members("x", 10, None).await.is_err(), "not an id");
    assert!(r.members("3", 10, Some("x")).await.is_err(), "not an id");
    let log = log.lock().unwrap().clone();
    assert!(
        log[0].starts_with("GET /api/v10/guilds/3/members?")
            && log[0].contains("limit=1000")
            && log[0].contains("after=6"),
        "{}",
        log[0]
    );
    assert!(
        log[1].starts_with("GET /api/v10/guilds/3/members/7"),
        "{}",
        log[1]
    );
    assert_eq!(log.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_changes_roles_reads_messages_and_sends_to_any_channel() {
    let (core, _dir) = core();
    let (_l, log) = with_api(&core).await;
    let r = rest(&core, 1);
    r.add_role("3", "7", "11").await.unwrap();
    r.remove_role("3", "7", "12").await.unwrap();
    let got = r.messages("50", 2, Some("30")).await.unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(
        (
            got[0].id.as_str(),
            got[0].author_name.as_str(),
            got[0].content.as_str()
        ),
        ("22", "Uu", "newer")
    );
    assert!(got[0].timestamp_ms > 0 && !got[0].author_is_bot);
    assert_eq!(r.send("60", "hello").await.unwrap(), "31");
    let id = r
        .send_buttons(
            "60",
            "pick",
            &[Button {
                custom_id: "g:1:a".into(),
                label: "A".into(),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    r.edit("60", &id, None, Some(&[])).await.unwrap();
    assert!(r.add_role("x", "7", "11").await.is_err(), "not an id");
    let log = log.lock().unwrap().clone();
    assert!(
        log[0].starts_with("PUT /api/v10/guilds/3/members/7/roles/11"),
        "{}",
        log[0]
    );
    assert!(
        log[1].starts_with("DELETE /api/v10/guilds/3/members/7/roles/12"),
        "{}",
        log[1]
    );
    assert!(
        log[2].starts_with("GET /api/v10/channels/50/messages?"),
        "{}",
        log[2]
    );
    assert!(
        log[2].contains("before=30") && log[2].contains("limit=2"),
        "{}",
        log[2]
    );
    assert!(log[3].starts_with("POST /api/v10/channels/60/messages") && log[3].contains("hello"));
    assert!(
        log[4].contains(r#""custom_id":"g:1:a""#) && log[4].contains(r#""components""#),
        "{}",
        log[4]
    );
    assert!(
        log[5].starts_with("PATCH /api/v10/channels/60/messages/31")
            && log[5].contains(r#""components":[]"#),
        "{}",
        log[5]
    );
    // A bot that is not connected is an error, not a panic.
    disconnect(&core, 1);
    assert!(rest(&core, 1).send("60", "x").await.is_err());
}

/// A press of a button as the gateway sends it, from `user` (holding `roles`) in channel 50 of server 3.
fn press_json(user: u64, roles: &[u64], custom_id: &str) -> Interaction {
    let mut i = serde_json::to_value(interaction_json(
        user,
        Some((3, roles)),
        "x",
        serde_json::json!([]),
    ))
    .unwrap();
    i["type"] = 3.into();
    i["data"] = serde_json::json!({"custom_id": custom_id, "component_type": 2});
    i["message"] = serde_json::to_value(message(31, ME, Some(3), "pick", &[])).unwrap();
    serde_json::from_value(i).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::type_complexity)]
async fn a_button_press_reaches_its_handler_and_the_reply_rewrites_the_message() {
    let (core, _dir) = core();
    let (l, log) = with_api(&core).await;
    edit(&core, CONFIG_KEY, 1, |c| *c = Some(role_cfg())).unwrap();
    // The presses the handler got: user, channel, message, button.
    type Presses = Vec<(String, String, String, String)>;
    let seen: Arc<Mutex<Presses>> = Arc::default();
    let s = seen.clone();
    add_button_handler(
        &core,
        "game",
        Arc::new(move |p: ButtonPress| {
            s.lock().unwrap().push((
                p.user_id.clone(),
                p.channel_id.clone(),
                p.message_id.clone(),
                p.custom_id.clone(),
            ));
            Box::pin(async move {
                Ok(match p.custom_id.as_str() {
                    "game:1:stop" => ButtonReply::Update {
                        text: Some("done".into()),
                        buttons: Some(vec![]),
                    },
                    "game:1:peek" => ButtonReply::Private("secret".into()),
                    _ => ButtonReply::Ignore,
                })
            })
        }),
    );
    let go = |i| commands::interaction(core.clone(), l.clone(), i);
    go(press_json(7, &[ROLE], "game:1:stop")).await;
    go(press_json(7, &[ROLE], "game:1:peek")).await;
    go(press_json(7, &[ROLE], "game:1:other")).await;
    // Without the role the handler is not reached; an unknown prefix is refused too.
    go(press_json(8, &[5], "game:1:stop")).await;
    go(press_json(7, &[ROLE], "nobody:1")).await;
    assert_eq!(seen.lock().unwrap().len(), 3);
    assert_eq!(
        seen.lock().unwrap()[0],
        ("7".into(), "50".into(), "31".into(), "game:1:stop".into())
    );
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 5);
    assert!(
        log.iter()
            .all(|l| l.starts_with("POST /api/v10/interactions/1/tok/callback"))
    );
    assert!(
        log[0].contains(r#""type":7"#)
            && log[0].contains("done")
            && log[0].contains(r#""components":[]"#),
        "{}",
        log[0]
    );
    assert!(
        log[1].contains(r#""type":4"#)
            && log[1].contains("secret")
            && log[1].contains(r#""flags":64"#),
        "{}",
        log[1]
    );
    assert!(log[2].contains(r#""type":6"#), "{}", log[2]);
    assert!(log[3].contains(r#""type":4"#) && log[3].contains(r#""flags":64"#));
    assert!(log[4].contains(r#""flags":64"#));
}

/// The bot's guilds past one page of 200 and a guild's channels.
#[tokio::test(flavor = "multi_thread")]
async fn rest_lists_the_guilds_and_a_guilds_channels() {
    let (core, _dir) = core();
    let (_l, log) = with_api(&core).await;
    let r = rest(&core, 1);
    let guilds = r.guilds().await.unwrap();
    assert_eq!(guilds.len(), 201);
    assert_eq!(
        guilds[0],
        HostGuild {
            id: "1".into(),
            name: "g1".into()
        }
    );
    assert_eq!(guilds[200].id, "1000");
    let channels = r.channels("3").await.unwrap();
    assert_eq!(
        channels[1],
        HostChannel {
            id: "50".into(),
            name: "general".into(),
            text: true,
            position: 1,
            parent_id: Some("40".into()),
        }
    );
    assert!(!channels[0].text && !channels[2].text);
    assert!(r.channels("x").await.is_err(), "not an id");
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 3);
    assert!(
        log[0].contains("/guilds?") && log[0].contains("limit=200") && !log[0].contains("after="),
        "{}",
        log[0]
    );
    assert!(log[1].contains("after=200"), "{}", log[1]);
    assert!(
        log[2].starts_with("GET /api/v10/guilds/3/channels"),
        "{}",
        log[2]
    );
}

fn picker() -> Vec<ComponentRow> {
    vec![
        ComponentRow::Select(SelectMenu {
            custom_id: "ch:pick".into(),
            placeholder: "Pick".into(),
            options: vec![SelectOption {
                label: "#general".into(),
                value: "50".into(),
                default: true,
            }],
            ..Default::default()
        }),
        ComponentRow::Buttons(vec![Button {
            custom_id: "ch:page:2".into(),
            label: "Next".into(),
            ..Default::default()
        }]),
    ]
}

/// A select menu row and a button row go out together, and rows Discord refuses never leave.
#[tokio::test(flavor = "multi_thread")]
async fn rest_sends_and_edits_a_select_menu_beside_a_button_row() {
    let (core, _dir) = core();
    let (_l, log) = with_api(&core).await;
    let r = rest(&core, 1);
    let id = r.send_components("60", "pick", &picker()).await.unwrap();
    r.edit_components("60", &id, Some("page 2"), Some(&picker()))
        .await
        .unwrap();
    let six = vec![picker()[1].clone(); 6];
    assert!(r.send_components("60", "x", &six).await.is_err());
    let mut many = picker();
    let ComponentRow::Select(s) = &mut many[0] else {
        unreachable!()
    };
    s.options = vec![s.options[0].clone(); 26];
    assert!(r.send_components("60", "x", &many).await.is_err());
    let empty = [ComponentRow::Buttons(vec![])];
    assert!(r.send_components("60", "x", &empty).await.is_err());
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 2);
    let body = |l: &str| -> serde_json::Value {
        serde_json::from_str(l.splitn(3, ' ').nth(2).unwrap()).unwrap()
    };
    assert!(log[0].starts_with("POST /api/v10/channels/60/messages"));
    assert!(log[1].starts_with("PATCH /api/v10/channels/60/messages/31"));
    for l in &log {
        let rows = &body(l)["components"];
        assert_eq!(rows.as_array().unwrap().len(), 2, "{l}");
        let select = &rows[0]["components"][0];
        assert_eq!(select["type"], 3);
        assert_eq!(select["custom_id"], "ch:pick");
        assert_eq!(select["placeholder"], "Pick");
        assert_eq!(select["options"][0]["value"], "50");
        assert_eq!(select["options"][0]["default"], true);
        assert_eq!(rows[1]["components"][0]["custom_id"], "ch:page:2");
    }
}

/// A choice in a select menu reaches the button handler with its values, and its reply rewrites the rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_select_menu_choice_reaches_its_handler_with_the_values() {
    let (core, _dir) = core();
    let (l, log) = with_api(&core).await;
    edit(&core, CONFIG_KEY, 1, |c| *c = Some(role_cfg())).unwrap();
    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let s = seen.clone();
    add_button_handler(
        &core,
        "ch",
        Arc::new(move |p: ButtonPress| {
            s.lock().unwrap().push(p.values.clone());
            Box::pin(async move {
                Ok(ButtonReply::UpdateRows {
                    text: Some("chosen".into()),
                    rows: Some(picker()),
                })
            })
        }),
    );
    let mut i = serde_json::to_value(press_json(7, &[ROLE], "ch:pick")).unwrap();
    i["data"] = serde_json::json!({"custom_id": "ch:pick", "component_type": 3, "values": ["50"]});
    commands::interaction(core.clone(), l.clone(), serde_json::from_value(i).unwrap()).await;
    commands::interaction(core.clone(), l.clone(), press_json(7, &[ROLE], "ch:page:2")).await;
    assert_eq!(*seen.lock().unwrap(), [vec!["50".to_string()], vec![]]);
    let log = log.lock().unwrap().clone();
    assert!(
        log[0].contains(r#""type":7"#)
            && log[0].contains("chosen")
            && log[0].contains(r#""custom_id":"ch:pick""#)
            && log[0].contains(r#""custom_id":"ch:page:2""#),
        "{}",
        log[0]
    );
}

/// Rows a host command sets come under its answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_commands_answer_carries_the_rows_it_set() {
    let (core, _dir) = core();
    let (l, log) = with_api(&core).await;
    edit(&core, CONFIG_KEY, 1, |c| *c = Some(role_cfg())).unwrap();
    add_command(
        &core,
        HostCommand {
            name: "channel".into(),
            description: "d".into(),
            options: Vec::new(),
            run: Arc::new(|call: HostCall| {
                Box::pin(async move {
                    call.set_components(&picker())?;
                    Ok("pick a channel".into())
                })
            }),
        },
    )
    .unwrap();
    let i = interaction_json(7, Some((3, &[ROLE])), "channel", serde_json::json!([]));
    commands::interaction(core.clone(), l.clone(), i).await;
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 2);
    assert!(log[0].contains(r#""type":5"#), "{}", log[0]);
    assert!(
        log[1].starts_with("PATCH /api/v10/webhooks/900/tok/messages/@original")
            && log[1].contains("pick a channel")
            && log[1].contains(r#""custom_id":"ch:pick""#),
        "{}",
        log[1]
    );
}

#[test]
fn a_channel_setting_changed_while_running_is_what_the_entrance_reads_next() {
    let (core, _dir) = core();
    let public = BotConfig {
        guilds: vec!["3".into()],
        ..cfg(true)
    };
    edit(&core, CONFIG_KEY, 1, |c| *c = Some(public)).unwrap();
    let rule = |core: &Core| {
        platform::get(core, NAME)
            .unwrap()
            .audience(1)
            .channels
            .get("50")
            .cloned()
    };
    assert_eq!(config(&core, 1).channel_mode("50"), Mode::Mention);
    assert_eq!(rule(&core), None);
    set_channel(&core, 1, "50", |c| {
        c.mode = Some(Mode::Listen);
        c.reply_rate = Some(25);
    })
    .unwrap();
    assert_eq!(config(&core, 1).channel_mode("50"), Mode::Listen);
    assert_eq!(config(&core, 1).channel_mode("51"), Mode::Mention);
    assert_eq!(
        rule(&core),
        Some(ChannelRule {
            mode: Some(Mode::Listen),
            reply_rate: Some(25)
        })
    );
    // The rest of the bot's settings stay, and a later change keeps what it does not touch.
    set_channel(&core, 1, "50", |c| c.mode = Some(Mode::Off)).unwrap();
    assert_eq!(
        rule(&core),
        Some(ChannelRule {
            mode: Some(Mode::Off),
            reply_rate: Some(25)
        })
    );
    assert_eq!(config(&core, 1).guilds, ["3"]);
    assert_eq!(config(&core, 1).owners, cfg(true).owners);
}
