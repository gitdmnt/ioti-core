//! OWNER: Discord. Two-way Discord: a bot with its own Discord bot token talks in Discord under its own
//! name and avatar, in its main thread, as if the user typed in the app.
//!
//! - Token: in the credential store (`AuthStore`: Keychain in release builds, auth.json in debug) as the
//!   API key of provider `discord-bot-<bot id>`. Checked with Discord before it is stored.
//! - `discord_bots` setting (UI): per bot id, `allowed_users` (Discord user ids; the application owner is
//!   filled in when the token is saved), `server_mentions` (also answer an owner's @mention in a server channel;
//!   DMs always work) and the public-server settings (`guilds`, `default_mode`, `channels`, `call_names`,
//!   `member_dms`, `blocked_users`; `route` sorts each message, design-multi-speaker 6.2). Read per message, so
//!   edits apply at once. Only the owner's main-conversation messages are taken so far; channels come with P7.
//! - `discord_state` setting (internal, ids only): per bot, the channel the user last wrote from, the newest
//!   message taken, whether the first DM was sent and the profile last synced.
//!
//! In: a message from an allowed user (a DM, or a server message mentioning the bot) becomes a user input of
//! the bot's thread with origin `discord`; images go along when the model takes images. Like a message typed
//! in the app it interrupts the running turn and runs next.
//! Out: the conversation answers where the user last wrote. After each turn, when the newest user input of
//! the thread came from Discord, the final text goes to that channel, split to 2,000 characters (tool calls
//! stay in the app; a typing indicator shows while the bot works). Images the reply shows (Markdown images
//! of local files, images `image_generate` saved in the turn) go as attachments of the part showing them
//! (`images`). Files the reply embeds (`![[path]]`) go in a code block, or attached when long (`embeds`).
//! A report card (the explanation and its form) that opens while the conversation is here is posted as text with numbered questions and lettered options, and the user may answer in words;
//! the bot records the answer with `report` answer, and a task's answer then goes to the task by itself. When
//! the conversation moves here while reports are unanswered, a short note names them (`forms::discord_hint`);
//! the bot fetches them with `report` list. A quick form (`ask_user`) is posted the same way, and the bot
//! records its answer with `ask_user` answer.
//! Connection: twilight-gateway keeps the session (heartbeats, resume, reconnects with backoff) and
//! twilight-http waits out rate limits; sends retry network errors, 429 and 5xx. After a new session (app
//! start, a long sleep) messages written in that channel meanwhile are fetched once (`catch_up`).

mod embeds;
mod images;
pub(crate) mod speakers;
mod split;

use std::collections::{HashMap, HashSet};
use std::future::IntoFuture;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use ioti_router::{Content, StopReason};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use twilight_gateway::{
    Event, EventTypeFlags, Intents, Shard, ShardId, ShardState, StreamExt as _,
};
use twilight_http::Client;
use twilight_http::error::ErrorType;
use twilight_http::response::Response;
use twilight_model::channel::Attachment;
use twilight_model::channel::Message as DMessage;
use twilight_model::channel::message::{AllowedMentions, MessageType};
use twilight_model::http::attachment::Attachment as Upload;
use twilight_model::id::Id;
use twilight_model::id::marker::{ApplicationMarker, ChannelMarker, UserMarker};
use twilight_model::oauth::Application;

use crate::events::RecvError;
use crate::i18n::{self, Lang, Msg};
use crate::{Core, CoreEvent, bots, forms, now_ms, reports};

pub const CONFIG_KEY: &str = "discord_bots";
const STATE_KEY: &str = "discord_state";
/// View Channels, Send Messages, Embed Links, Attach Files, Read Message History.
const PERMISSIONS: u64 = 117_760;
/// Discord shows a typing indicator for about 10 seconds.
const TYPING_EVERY: Duration = Duration::from_secs(8);
const TYPING_MAX: Duration = Duration::from_secs(30 * 60);
/// Messages written while the connection was down: at most this many, at most this old.
const CATCH_UP_LIMIT: u16 = 20;
const CATCH_UP_MAX_AGE_MS: i64 = 12 * 3_600_000;
/// A reply needing more messages than this goes as one Markdown file.
const MAX_PARTS: usize = 8;
const MAX_IMAGE_BYTES: u64 = 20 << 20;
/// Size budget of one image passed to the model (resized and re-encoded to fit).
const IMAGE_BUDGET: usize = 750 * 1024;
const SEND_ATTEMPTS: u32 = 4;

/// Credential store provider id holding the bot's Discord token.
pub fn token_key(bot_id: i64) -> String {
    format!("discord-bot-{bot_id}")
}

/// What a public channel does with messages (design-multi-speaker 6.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Ignores everything.
    Off,
    /// Answers messages aimed at the bot.
    #[default]
    Mention,
    /// Also reads the others, and answers some of them (`reply_rate`).
    Listen,
}

/// Per-channel settings of a public server; what is missing falls back to the bot's defaults.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChannelConfig {
    #[serde(default)]
    pub mode: Option<Mode>,
    /// Percent chance of answering a message not aimed at the bot, in `listen` (default 30).
    #[serde(default)]
    pub reply_rate: Option<u8>,
}

/// The tools a conversation in a Discord channel starts with (design-thread-unification 3.4.4): web search,
/// web_fetch (of public addresses only, as in every channel), memory and skills. No files, shell, tasks, reports,
/// forms, routines, letters or skill writing: whoever talks there could use them. The owner adds more by name.
pub const CHANNEL_DEFAULT: &[&str] = &[
    "memory_add",
    "memory_get",
    "memory_remove",
    "memory_search",
    "memory_update",
    "skill",
    "web_fetch",
    "web_search",
];

/// `CHANNEL_DEFAULT` as `thread::ensure_channel` takes it.
pub fn channel_default() -> Vec<String> {
    CHANNEL_DEFAULT.iter().map(|s| s.to_string()).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BotConfig {
    /// Discord user ids treated as the owner (JSON name `allowed_users`, as the app writes it).
    #[serde(default, rename = "allowed_users")]
    pub owners: Vec<String>,
    /// Answer an owner's @mention in a server that is not public (DMs always).
    #[serde(default = "yes")]
    pub server_mentions: bool,
    /// Servers where everyone talks in channels. Empty: no public conversation.
    #[serde(default)]
    pub guilds: Vec<String>,
    #[serde(default)]
    pub default_mode: Mode,
    /// By channel id.
    #[serde(default)]
    pub channels: HashMap<String, ChannelConfig>,
    /// Names that count as calling the bot when a message starts with one.
    #[serde(default)]
    pub call_names: Vec<String>,
    /// Take DMs from people other than the owner.
    #[serde(default)]
    pub member_dms: bool,
    #[serde(default)]
    pub blocked_users: Vec<String>,
}

fn yes() -> bool {
    true
}

impl Default for BotConfig {
    fn default() -> Self {
        Self {
            owners: Vec::new(),
            server_mentions: true,
            guilds: Vec::new(),
            default_mode: Mode::default(),
            channels: HashMap::new(),
            call_names: Vec::new(),
            member_dms: false,
            blocked_users: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BotState {
    /// Where the user last wrote from: replies go there.
    #[serde(default)]
    channel_id: Option<u64>,
    /// The newest message taken (snowflakes grow with time, across channels).
    #[serde(default)]
    last_message_id: Option<u64>,
    #[serde(default)]
    greeted: bool,
    /// Hash of the name and avatar last set on the Discord bot user.
    #[serde(default)]
    profile: Option<String>,
}

/// What the bot's settings show.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Status {
    /// off (no token) | connecting | online | error (stopped: Discord refused the token)
    pub state: String,
    /// The Discord bot user's name, once connected.
    pub user: Option<String>,
    /// Adds the bot to a server of the user's (needed once: a bot can only DM people it shares a server with).
    pub invite_url: Option<String>,
    /// Servers the bot is in.
    pub guilds: usize,
    /// The last problem (English), also while online (e.g. the first DM could not be sent).
    pub error: Option<String>,
}

pub fn config(core: &Core, bot_id: i64) -> BotConfig {
    map::<BotConfig>(core, CONFIG_KEY)
        .remove(&bot_id.to_string())
        .unwrap_or_default()
}

fn state(core: &Core, bot_id: i64) -> BotState {
    map::<BotState>(core, STATE_KEY)
        .remove(&bot_id.to_string())
        .unwrap_or_default()
}

fn map<T: DeserializeOwned>(core: &Core, key: &str) -> HashMap<String, T> {
    match core.db.setting::<HashMap<String, T>>(key) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            tracing::warn!("setting {key}: {e:#}");
            HashMap::new()
        }
    }
}

/// Serializes read-modify-write of the two settings maps.
static MAPS: Mutex<()> = Mutex::new(());

/// Applies `f` to the bot's entry (`None` when absent; set it to `None` to drop the entry).
fn edit<T: Serialize + DeserializeOwned>(
    core: &Core,
    key: &str,
    bot_id: i64,
    f: impl FnOnce(&mut Option<T>),
) -> anyhow::Result<()> {
    let _g = MAPS.lock().unwrap();
    let mut m = map::<T>(core, key);
    let mut entry = m.remove(&bot_id.to_string());
    f(&mut entry);
    if let Some(e) = entry {
        m.insert(bot_id.to_string(), e);
    }
    core.db.set_setting(key, &m)
}

fn edit_state(core: &Core, bot_id: i64, f: impl FnOnce(&mut BotState)) {
    let r = edit::<BotState>(core, STATE_KEY, bot_id, |s| f(s.get_or_insert_default()));
    if let Err(e) = r {
        tracing::warn!("discord state of bot {bot_id}: {e:#}");
    }
}

// ---- connections ------------------------------------------------------------------------------------

struct Live {
    bot_id: i64,
    http: Client,
    cancel: CancellationToken,
    status: Mutex<Status>,
    me: Mutex<Option<Id<UserMarker>>>,
    typing: Mutex<Option<CancellationToken>>,
    /// Keeps the parts of one reply together and replies in order.
    send: tokio::sync::Mutex<()>,
    greet: tokio::sync::Mutex<()>,
    inbox: mpsc::UnboundedSender<Vec<DMessage>>,
}

/// Keyed by Core address and bot id, like the bot runtimes (tests run several Cores).
type Conns = HashMap<(usize, i64), Arc<Live>>;

static CONNS: LazyLock<Mutex<Conns>> = LazyLock::new(Mutex::default);

fn conn_key(core: &Core, bot_id: i64) -> (usize, i64) {
    (core as *const Core as usize, bot_id)
}

fn live(core: &Core, bot_id: i64) -> Option<Arc<Live>> {
    CONNS.lock().unwrap().get(&conn_key(core, bot_id)).cloned()
}

fn set_status(core: &Core, live: &Live, f: impl FnOnce(&mut Status)) {
    let changed = {
        let mut s = live.status.lock().unwrap();
        let before = s.clone();
        f(&mut s);
        *s != before
    };
    if changed {
        core.emit(CoreEvent::DiscordChanged {
            bot_id: live.bot_id,
        });
    }
}

pub fn status(core: &Core, bot_id: i64) -> Status {
    match live(core, bot_id) {
        Some(l) => l.status.lock().unwrap().clone(),
        None => Status {
            state: "off".into(),
            ..Default::default()
        },
    }
}

/// Connects every bot that has a token, and announces forms and queued reports to Discord.
pub fn start(core: Arc<Core>) {
    let events = core.events.subscribe();
    core.spawn(watch(Arc::downgrade(&core), events));
    core.clone().spawn(async move {
        for bot in bots::list(&core).unwrap_or_default() {
            connect(&core, bot.id).await;
        }
    });
}

/// (Re)connects the bot with its stored token; disconnects it when there is none.
pub async fn connect(core: &Arc<Core>, bot_id: i64) {
    disconnect(core, bot_id);
    let Some(token) = core.auth.credential(&token_key(bot_id)).await else {
        return;
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let live = Arc::new(Live {
        bot_id,
        http: Client::new(token.clone()),
        cancel: CancellationToken::new(),
        status: Mutex::new(Status {
            state: "connecting".into(),
            ..Default::default()
        }),
        me: Mutex::new(None),
        typing: Mutex::new(None),
        send: tokio::sync::Mutex::new(()),
        greet: tokio::sync::Mutex::new(()),
        inbox: tx,
    });
    CONNS
        .lock()
        .unwrap()
        .insert(conn_key(core, bot_id), live.clone());
    core.emit(CoreEvent::DiscordChanged { bot_id });
    tokio::spawn(inbox(Arc::downgrade(core), live.clone(), rx));
    tokio::spawn(run(Arc::downgrade(core), live, token));
}

fn disconnect(core: &Core, bot_id: i64) {
    let old = CONNS.lock().unwrap().remove(&conn_key(core, bot_id));
    if let Some(l) = old {
        l.cancel.cancel();
        stop_typing(&l);
        core.emit(CoreEvent::DiscordChanged { bot_id });
    }
}

/// Checks `token` with Discord, stores it, lets the application owner in when nobody is allowed yet, and
/// connects. A token Discord refuses is not stored.
pub async fn set_token(core: &Arc<Core>, bot_id: i64, token: &str) -> anyhow::Result<Status> {
    bots::get(core, bot_id)?;
    let token = token.trim();
    let token = token
        .strip_prefix("Bot ")
        .unwrap_or(token)
        .trim()
        .to_string();
    anyhow::ensure!(!token.is_empty(), "the Discord token is empty");
    let http = Client::new(token.clone());
    let app = match http.current_user_application().await {
        Ok(r) => r.model().await?,
        Err(e) if unauthorized(&e) => anyhow::bail!(
            "Discord refused this token. Copy it again with Reset Token on the Bot page of the Developer Portal."
        ),
        Err(e) => return Err(anyhow::Error::new(e).context("checking the token with Discord")),
    };
    core.auth.set_api_key(&token_key(bot_id), &token)?;
    // Another application: its DM channel and messages are not this one's.
    edit::<BotState>(core, STATE_KEY, bot_id, |s| *s = None)?;
    allow_owner(core, bot_id, &app)?;
    connect(core, bot_id).await;
    Ok(status(core, bot_id))
}

pub fn remove_token(core: &Core, bot_id: i64) -> anyhow::Result<()> {
    disconnect(core, bot_id);
    core.auth.remove(&token_key(bot_id))?;
    edit::<BotState>(core, STATE_KEY, bot_id, |s| *s = None)
}

/// The bot was deleted: drops its connection, token and settings.
pub fn forget_bot(core: &Core, bot_id: i64) {
    disconnect(core, bot_id);
    let r = core
        .auth
        .remove(&token_key(bot_id))
        .and_then(|_| edit::<BotState>(core, STATE_KEY, bot_id, |s| *s = None))
        .and_then(|_| edit::<BotConfig>(core, CONFIG_KEY, bot_id, |c| *c = None));
    if let Err(e) = r {
        tracing::warn!("forgetting the Discord setup of bot {bot_id}: {e:#}");
    }
}

/// Lets the application owner (the team owner for a team app) in when no user is allowed yet: whoever made
/// the token, so nobody has to look up their user id.
fn allow_owner(core: &Core, bot_id: i64, app: &Application) -> anyhow::Result<()> {
    let owner = (app.team.as_ref().map(|t| t.owner_user_id)).or(app.owner.as_ref().map(|u| u.id));
    let Some(owner) = owner else { return Ok(()) };
    edit::<BotConfig>(core, CONFIG_KEY, bot_id, |c| {
        let c = c.get_or_insert_default();
        if c.owners.iter().all(|u| u.trim().is_empty()) {
            c.owners = vec![owner.to_string()];
        }
    })
}

/// The bot's name or avatar changed in the app: set them on the Discord bot user too.
pub fn bot_updated(core: &Arc<Core>, bot_id: i64) {
    let Some(live) = live(core, bot_id) else {
        return;
    };
    let task = core.clone();
    core.spawn(async move { sync_profile(&task, &live).await });
}

fn invite_url(app: Id<ApplicationMarker>) -> String {
    format!(
        "https://discord.com/oauth2/authorize?client_id={app}&scope=bot&permissions={PERMISSIONS}"
    )
}

/// Close codes after which Discord will not take the session back.
fn close_reason(code: u16) -> String {
    match code {
        4004 => {
            "Discord refused the token (it was reset or is wrong). Paste the current token again."
                .into()
        }
        4013 | 4014 => format!("Discord refused the requested intents (close code {code})."),
        _ => format!("Discord closed the connection (close code {code})."),
    }
}

async fn run(core: Weak<Core>, live: Arc<Live>, token: String) {
    // No privileged intent: Discord sends the content of DMs and of messages mentioning the bot anyway.
    let intents = Intents::DIRECT_MESSAGES | Intents::GUILD_MESSAGES | Intents::GUILDS;
    let mut shard = Shard::new(ShardId::ONE, token, intents);
    let wanted = EventTypeFlags::READY
        | EventTypeFlags::RESUMED
        | EventTypeFlags::GUILD_CREATE
        | EventTypeFlags::GUILD_DELETE
        | EventTypeFlags::MESSAGE_CREATE;
    let mut guilds = HashSet::new();
    loop {
        let item = tokio::select! {
            _ = live.cancel.cancelled() => break,
            item = shard.next_event(wanted) => item,
        };
        let Some(core) = core.upgrade() else { break };
        let event = match item {
            None => break,
            Some(Ok(e)) => e,
            Some(Err(e)) => {
                tracing::warn!("discord bot {}: {e}", live.bot_id);
                set_status(&core, &live, |s| {
                    s.state = "connecting".into();
                    s.error = Some(e.to_string());
                });
                continue;
            }
        };
        match event {
            Event::Ready(r) => {
                *live.me.lock().unwrap() = Some(r.user.id);
                guilds = r.guilds.iter().map(|g| g.id).collect();
                set_status(&core, &live, |s| {
                    s.state = "online".into();
                    s.user = Some(r.user.name.clone());
                    s.invite_url = Some(invite_url(r.application.id));
                    s.guilds = guilds.len();
                    s.error = None;
                });
                let live = live.clone();
                tokio::spawn(async move { after_ready(&core, &live).await });
            }
            Event::Resumed => set_status(&core, &live, |s| {
                s.state = "online".into();
                s.error = None;
            }),
            Event::GuildCreate(g) => {
                guilds.insert(g.id());
                set_status(&core, &live, |s| s.guilds = guilds.len());
                let live = live.clone();
                tokio::spawn(async move { greet(&core, &live).await });
            }
            Event::GuildDelete(g) => {
                guilds.remove(&g.id);
                set_status(&core, &live, |s| s.guilds = guilds.len());
            }
            Event::MessageCreate(m) => {
                let _ = live.inbox.send(vec![m.message]);
            }
            Event::GatewayClose(frame) => {
                let fatal = matches!(shard.state(), ShardState::FatallyClosed);
                let reason = frame.map(|f| close_reason(f.code));
                tracing::warn!("discord bot {} closed: {reason:?}", live.bot_id);
                set_status(&core, &live, |s| {
                    s.state = if fatal { "error" } else { "connecting" }.into();
                    s.error = reason;
                });
            }
            _ => {}
        }
    }
}

async fn after_ready(core: &Arc<Core>, live: &Arc<Live>) {
    if config(core, live.bot_id).owners.is_empty() {
        match live.http.current_user_application().await {
            Ok(r) => match r.model().await {
                Ok(app) => {
                    if let Err(e) = allow_owner(core, live.bot_id, &app) {
                        tracing::warn!("discord allow owner: {e:#}");
                    }
                }
                Err(e) => tracing::warn!("discord application: {e}"),
            },
            Err(e) => tracing::warn!("discord application: {e}"),
        }
    }
    sync_profile(core, live).await;
    greet(core, live).await;
    catch_up(core, live).await;
}

/// Sets the bot's name and image avatar on the Discord bot user, once per change.
async fn sync_profile(core: &Arc<Core>, live: &Live) {
    let Ok(bot) = bots::get(core, live.bot_id) else {
        return;
    };
    let hash = sha2::Sha256::digest(format!("{}\0{}", bot.name, bot.avatar));
    let key: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    if state(core, live.bot_id).profile.as_deref() == Some(key.as_str()) {
        return;
    }
    let current = live.status.lock().unwrap().user.clone();
    let name = bot.name.trim();
    let mut req = live.http.update_current_user();
    if current.as_deref() != Some(name) {
        req = req.username(name);
    }
    let avatar = avatar_data(&bot.avatar);
    if avatar.is_some() {
        req = req.avatar(avatar.as_deref());
    }
    match req.await {
        Ok(_) => {
            edit_state(core, live.bot_id, |s| s.profile = Some(key));
            set_status(core, live, |s| s.user = Some(name.to_string()));
        }
        Err(e) => {
            tracing::warn!("discord bot {} profile: {e}", live.bot_id);
            set_status(core, live, |s| {
                s.error = Some(format!("Could not set the name or avatar on Discord: {e}"))
            });
        }
    }
}

/// The app avatar (a data URI; empty = initials, left alone) as Discord image data: PNG, JPEG and GIF as
/// they are, anything else (the avatar editor saves WebP) converted to PNG.
fn avatar_data(avatar: &str) -> Option<String> {
    let rest = avatar.strip_prefix("data:")?;
    let (mime, data) = rest.split_once(";base64,")?;
    if matches!(mime, "image/png" | "image/jpeg" | "image/gif") {
        return Some(avatar.to_string());
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let img = image::load_from_memory(&b64.decode(data).ok()?).ok()?;
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(format!("data:image/png;base64,{}", b64.encode(png)))
}

/// Sends the first DM to the first allowed user once the bot shares a server with them, so the DM is there
/// to reply to.
async fn greet(core: &Arc<Core>, live: &Live) {
    let _g = live.greet.lock().await;
    if state(core, live.bot_id).greeted || live.status.lock().unwrap().guilds == 0 {
        return;
    }
    let first = config(core, live.bot_id).owners.into_iter().next();
    let Some(user) = first
        .and_then(|u| u.trim().parse().ok())
        .and_then(Id::new_checked)
    else {
        return;
    };
    let Ok(bot) = bots::get(core, live.bot_id) else {
        return;
    };
    let lang = i18n::lang(core);
    let sent = async {
        let channel = live
            .http
            .create_private_channel(user)
            .await?
            .model()
            .await?;
        send_text(
            live,
            channel.id,
            &Msg::DiscordHello { name: &bot.name }.text(lang),
            lang,
        )
        .await?;
        anyhow::Ok(channel.id)
    }
    .await;
    match sent {
        Ok(channel) => edit_state(core, live.bot_id, |s| {
            s.greeted = true;
            s.channel_id.get_or_insert(channel.get());
        }),
        Err(e) => {
            tracing::warn!("discord bot {} first DM: {e:#}", live.bot_id);
            set_status(core, live, |s| {
                s.error = Some(format!("Could not send the first DM: {e:#}"))
            });
        }
    }
}

/// After a new session: messages written in the reply channel while the connection was down.
async fn catch_up(core: &Arc<Core>, live: &Live) {
    let st = state(core, live.bot_id);
    let (Some(channel), Some(after)) = (
        st.channel_id.and_then(Id::new_checked),
        st.last_message_id.and_then(Id::new_checked),
    ) else {
        return;
    };
    let fetched = async {
        let r = live
            .http
            .channel_messages(channel)
            .after(after)
            .limit(CATCH_UP_LIMIT)
            .await?;
        anyhow::Ok(r.models().await?)
    }
    .await;
    let mut missed = match fetched {
        Ok(m) => m,
        Err(e) => return tracing::warn!("discord bot {} catch up: {e:#}", live.bot_id),
    };
    let cutoff = now_ms() - CATCH_UP_MAX_AGE_MS;
    missed.retain(|m| m.timestamp.as_micros() / 1000 >= cutoff);
    missed.sort_by_key(|m| m.id);
    if !missed.is_empty() {
        let _ = live.inbox.send(missed);
    }
}

// ---- in ---------------------------------------------------------------------------------------------

/// Takes messages in arrival order (image downloads must not reorder them).
async fn inbox(core: Weak<Core>, live: Arc<Live>, mut rx: mpsc::UnboundedReceiver<Vec<DMessage>>) {
    while let Some(batch) = rx.recv().await {
        let Some(core) = core.upgrade() else { break };
        if live.cancel.is_cancelled() {
            break;
        }
        if let Err(e) = take(&core, &live, batch).await {
            tracing::warn!("discord bot {} message: {e:#}", live.bot_id);
        }
    }
}

/// A channel: a server channel, or the DM of a non-owner (design-multi-speaker 2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelKey {
    pub guild_id: Option<u64>,
    pub channel_id: u64,
}

/// Where a message goes (design-multi-speaker 6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Ignore,
    /// The main conversation.
    Main,
    /// Starts a turn in the channel's conversation.
    Channel {
        channel: ChannelKey,
        addressed: bool,
    },
    /// Only context of the channel.
    Ambient(ChannelKey),
}

fn listed(list: &[String], id: u64) -> bool {
    let id = id.to_string();
    list.iter().any(|u| u.trim() == id)
}

fn is_blocked(cfg: &BotConfig, m: &DMessage) -> bool {
    listed(&cfg.blocked_users, m.author.id.get())
}

/// The mode of a channel of a public server; None when the server is not public.
fn channel_mode(cfg: &BotConfig, m: &DMessage) -> Option<Mode> {
    let guild = m.guild_id?.to_string();
    if !cfg.guilds.iter().any(|g| g.trim() == guild) {
        return None;
    }
    let channel = cfg.channels.get(&m.channel_id.to_string());
    Some(channel.and_then(|c| c.mode).unwrap_or(cfg.default_mode))
}

/// The bot's mention, a reply to the bot, or a message starting with one of its call names.
fn addressed(cfg: &BotConfig, me: Option<Id<UserMarker>>, m: &DMessage) -> bool {
    let Some(me) = me else { return false };
    m.mentions.iter().any(|u| u.id == me)
        || m.referenced_message
            .as_ref()
            .is_some_and(|r| r.author.id == me)
        || cfg
            .call_names
            .iter()
            .map(|n| n.trim())
            .any(|n| !n.is_empty() && m.content.trim_start().starts_with(n))
}

const DEFAULT_REPLY_RATE: u8 = 30;

/// `roll` is a number in 0..100 drawn for this message (`reply_rate` is compared with it).
fn route(cfg: &BotConfig, me: Option<Id<UserMarker>>, m: &DMessage, roll: u8) -> Route {
    if m.author.bot || Some(m.author.id) == me || is_blocked(cfg, m) {
        return Route::Ignore;
    }
    if !matches!(m.kind, MessageType::Regular | MessageType::Reply) {
        return Route::Ignore;
    }
    let owner = listed(&cfg.owners, m.author.id.get());
    let Some(guild) = m.guild_id else {
        let channel = ChannelKey {
            guild_id: None,
            channel_id: m.channel_id.get(),
        };
        return if owner {
            Route::Main
        } else if cfg.member_dms {
            Route::Channel {
                channel,
                addressed: true,
            }
        } else {
            Route::Ignore
        };
    };
    let Some(mode) = channel_mode(cfg, m) else {
        let mentioned = me.is_some_and(|me| m.mentions.iter().any(|u| u.id == me));
        return if owner && cfg.server_mentions && mentioned {
            Route::Main
        } else {
            Route::Ignore
        };
    };
    let channel = ChannelKey {
        guild_id: Some(guild.get()),
        channel_id: m.channel_id.get(),
    };
    let to_bot = addressed(cfg, me, m);
    match mode {
        Mode::Off => Route::Ignore,
        _ if to_bot => Route::Channel {
            channel,
            addressed: true,
        },
        Mode::Mention => Route::Ignore,
        Mode::Listen => {
            let rate = cfg
                .channels
                .get(&m.channel_id.to_string())
                .and_then(|c| c.reply_rate)
                .unwrap_or(DEFAULT_REPLY_RATE);
            if roll < rate {
                Route::Channel {
                    channel,
                    addressed: false,
                }
            } else {
                Route::Ambient(channel)
            }
        }
    }
}

/// A message shown to the `DiscordHook`.
#[derive(Clone, Debug, PartialEq)]
pub struct HookMessage {
    pub id: u64,
    pub channel_id: u64,
    /// None in a DM.
    pub guild_id: Option<u64>,
    pub author_id: u64,
    pub author_name: String,
    /// The text as written, the bot's mention included.
    pub content: String,
    pub mentions_bot: bool,
    /// The channel's mode when its server is public (`guilds`); None in a DM or another server. The hook may
    /// leave `Off` channels alone.
    pub mode: Option<Mode>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HookResult {
    /// Goes on as usual.
    Pass,
    /// The hook dealt with it: the message reaches neither the thread nor any buffer. `Some` is sent to the same
    /// channel through the normal send path.
    Handled(Option<String>),
}

/// Sees each message of a person before the channel's mode and the owner list are looked at (so it works in
/// any channel, mentioned or not), after the messages of bots, of the bot itself and of `blocked_users` are
/// dropped. Set once
/// with `set_hook`. Runs on the inbox task: keep it short.
pub trait DiscordHook: Send + Sync {
    fn on_message(&self, bot_id: i64, msg: &HookMessage) -> HookResult;
}

/// Installs the hook (the first call wins). The ioti app installs none.
pub fn set_hook(core: &Core, hook: Arc<dyn DiscordHook>) {
    let _ = core.discord_hook.set(hook);
}

/// Some(reply) when the hook handled `m`.
fn hooked(
    core: &Core,
    cfg: &BotConfig,
    bot_id: i64,
    me: Option<Id<UserMarker>>,
    m: &DMessage,
) -> Option<Option<String>> {
    let hook = core.discord_hook.get()?;
    if m.author.bot
        || Some(m.author.id) == me
        || !matches!(m.kind, MessageType::Regular | MessageType::Reply)
    {
        return None;
    }
    let msg = HookMessage {
        id: m.id.get(),
        channel_id: m.channel_id.get(),
        guild_id: m.guild_id.map(|g| g.get()),
        author_id: m.author.id.get(),
        author_name: m.author.name.clone(),
        content: m.content.clone(),
        mentions_bot: me.is_some_and(|me| m.mentions.iter().any(|u| u.id == me)),
        mode: channel_mode(cfg, m),
    };
    match hook.on_message(bot_id, &msg) {
        HookResult::Pass => None,
        HookResult::Handled(reply) => Some(reply),
    }
}

/// Sends `text` to a channel as the bot, like any reply (split, nobody pinged). For the hook's own replies
/// and for later messages (a timer, a jail release).
pub async fn send_to(core: &Core, bot_id: i64, channel_id: u64, text: &str) -> anyhow::Result<()> {
    let live = live(core, bot_id)
        .ok_or_else(|| anyhow::anyhow!("bot {bot_id} is not connected to Discord"))?;
    let channel = Id::new_checked(channel_id).ok_or_else(|| anyhow::anyhow!("bad channel id"))?;
    send_text(&live, channel, text, i18n::lang(core)).await
}

/// The text without the bot's own mention.
fn clean_text(m: &DMessage, me: Option<Id<UserMarker>>) -> String {
    let mut text = m.content.clone();
    if let Some(me) = me {
        text = text
            .replace(&format!("<@{me}>"), "")
            .replace(&format!("<@!{me}>"), "");
    }
    text.trim().to_string()
}

fn is_image(a: &Attachment) -> bool {
    match &a.content_type {
        Some(t) => t.starts_with("image/"),
        None => {
            let name = a.filename.to_ascii_lowercase();
            [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .any(|e| name.ends_with(e))
        }
    }
}

async fn fetch_image(a: &Attachment) -> Option<Content> {
    if a.size > MAX_IMAGE_BYTES {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .ok()?;
    let resp = client
        .get(&a.url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let bytes = resp.bytes().await.ok()?;
    let img = tokio::task::spawn_blocking(move || {
        ioti_web::fetch::binary::resize_image(&bytes, IMAGE_BUDGET)
    })
    .await
    .ok()??;
    Some(Content::Image {
        mime_type: img.mime_type,
        data: base64::engine::general_purpose::STANDARD.encode(img.buffer),
    })
}

async fn take(core: &Arc<Core>, live: &Arc<Live>, batch: Vec<DMessage>) -> anyhow::Result<()> {
    let cfg = config(core, live.bot_id);
    let me = *live.me.lock().unwrap();
    let seen = state(core, live.bot_id).last_message_id.unwrap_or(0);
    let bot = bots::get(core, live.bot_id)?;
    let images_ok =
        (core.catalog.get(&bot.model)).is_some_and(|m| m.input.iter().any(|i| i == "image"));
    let mut content = Vec::new();
    let mut commands = Vec::new();
    let (mut skipped, mut last) = (0, None);
    let mut handled = 0;
    for m in &batch {
        if m.id.get() <= seen {
            continue;
        }
        // The hook sees every message of a person, before the channel's mode and the allow list.
        if is_blocked(&cfg, m) {
            continue;
        }
        if let Some(reply) = hooked(core, &cfg, live.bot_id, me, m) {
            handled = handled.max(m.id.get());
            if let Some(text) = reply {
                let lang = i18n::lang(core);
                if let Err(e) = send_text(live, m.channel_id, &text, lang).await {
                    tracing::warn!("discord bot {} hook reply: {e:#}", live.bot_id);
                }
            }
            continue;
        }
        // Channels (`Channel`, `Ambient`) are not connected yet (P7, P8).
        if route(&cfg, me, m, rand::random_range(0..100)) != Route::Main {
            continue;
        }
        last = Some(m);
        let text = clean_text(m, me);
        // A built-in command (`/compact`, slash.rs) runs on its own and is answered here; it is not a message.
        if let Some((b, args)) = crate::slash::builtin(&text) {
            commands.push((b, args.to_string(), m.channel_id));
            continue;
        }
        if !text.is_empty() {
            content.push(Content::Text { text });
        }
        for a in &m.attachments {
            if !is_image(a) {
                // Signed CDN links stay readable for about a day; the bot can fetch them.
                content.push(Content::Text {
                    text: format!("[attachment {} ({} bytes)] {}", a.filename, a.size, a.url),
                });
            } else if !images_ok {
                skipped += 1;
            } else {
                match fetch_image(a).await {
                    Some(img) => content.push(img),
                    None => skipped += 1,
                }
            }
        }
    }
    if handled > 0 {
        // Handled messages are not taken again after a reconnect (`catch_up`), but they do not move the reply channel.
        edit_state(core, live.bot_id, |s| {
            s.last_message_id = s.last_message_id.max(Some(handled));
        });
    }
    let Some(last) = last else { return Ok(()) };
    let channel = last.channel_id;
    edit_state(core, live.bot_id, |s| {
        s.channel_id = Some(channel.get());
        s.last_message_id = s.last_message_id.max(Some(last.id.get()));
    });
    let lang = i18n::lang(core);
    if skipped > 0 {
        let notice = Msg::DiscordImagesSkipped {
            n: skipped,
            unsupported: !images_ok,
        }
        .text(lang);
        if let Err(e) = send_text(live, channel, &notice, lang).await {
            tracing::warn!("discord bot {} notice: {e:#}", live.bot_id);
        }
    }
    for (b, args, channel) in commands {
        let (core, live) = (core.clone(), live.clone());
        // The owner's message to the default conversation (`Route::Main`): `/tool` goes to its thread.
        let cx = crate::slash::CommandCx::owner_in(bot.thread_id);
        tokio::spawn(async move {
            let text = if b.app_only() {
                Msg::SlashAppOnly { name: b.name() }.text(lang)
            } else {
                match crate::slash::run(&core, &cx, b, &args).await {
                    Ok(done) => crate::slash::done_text(&done, lang),
                    Err(e) => format!("/{}: {e:#}", b.name()),
                }
            };
            if let Err(e) = send_text(&live, channel, &text, lang).await {
                tracing::warn!("discord bot {} command answer: {e:#}", live.bot_id);
            }
        });
    }
    if content.is_empty() {
        return Ok(());
    }
    start_typing(core, live, channel);
    if let Err(e) = bots::send_user_input(core, live.bot_id, content, "discord") {
        stop_typing(live);
        // A skill that is not there or switched off (`/skill:<name>`): say so where the user wrote.
        if let Err(e) = send_text(live, channel, &format!("{e:#}"), lang).await {
            tracing::warn!("discord bot {} notice: {e:#}", live.bot_id);
        }
        return Err(e);
    }
    Ok(())
}

fn start_typing(core: &Arc<Core>, live: &Arc<Live>, channel: Id<ChannelMarker>) {
    let token = CancellationToken::new();
    if let Some(old) = live.typing.lock().unwrap().replace(token.clone()) {
        old.cancel();
    }
    let rt = core.clone();
    let (core, live) = (Arc::downgrade(core), live.clone());
    rt.spawn(async move {
        let started = Instant::now();
        while started.elapsed() < TYPING_MAX && !token.is_cancelled() {
            let _ = live.http.create_typing_trigger(channel).await;
            tokio::select! {
                _ = token.cancelled() => break,
                _ = tokio::time::sleep(TYPING_EVERY) => {}
            }
            // The turn ended without a reply here (stopped in the app, or it never started).
            let Some(core) = core.upgrade() else { break };
            let idle = bots::get(&core, live.bot_id)
                .is_ok_and(|b| matches!(b.status.as_str(), "idle" | "blocked"));
            if idle && started.elapsed() > Duration::from_secs(20) {
                break;
            }
        }
    });
}

fn stop_typing(live: &Live) {
    if let Some(t) = live.typing.lock().unwrap().take() {
        t.cancel();
    }
}

// ---- out --------------------------------------------------------------------------------------------

/// Where the conversation answers: the channel the user last wrote from, when the newest user input of
/// the bot's thread came from Discord (a message typed in the app takes the conversation back).
fn reply_channel(core: &Core, bot_id: i64) -> Option<Id<ChannelMarker>> {
    let bot = bots::get(core, bot_id).ok()?;
    let (origin, _) = crate::thread::last_user_input(core, bot.thread_id).ok()??;
    if origin != "discord" {
        return None;
    }
    state(core, bot_id).channel_id.and_then(Id::new_checked)
}

/// The conversation is in Discord now: the bot is connected and the user last wrote there.
pub fn in_discord(core: &Core, bot_id: i64) -> bool {
    live(core, bot_id).is_some() && reply_channel(core, bot_id).is_some()
}

/// A turn of the bot ended (`None`: it failed before running; `turn` = its messages, for the images
/// `image_generate` saved). Sends its final text, with the images it shows, to Discord when the
/// conversation is there; an aborted turn sends nothing (the next one answers).
pub fn turn_ended(
    core: &Arc<Core>,
    bot_id: i64,
    result: Option<(&str, StopReason)>,
    turn: &[ioti_router::Message],
) {
    let Some(live) = live(core, bot_id) else {
        return;
    };
    let lang = i18n::lang(core);
    let failed = || Msg::DiscordTurnFailed.text(lang);
    let text = match result {
        Some((_, StopReason::Aborted)) => return,
        Some((answer, StopReason::Error)) if !answer.trim().is_empty() => {
            format!("{}\n\n{}", answer.trim(), failed())
        }
        Some((_, StopReason::Error)) | None => failed(),
        Some((answer, _)) => answer.trim().to_string(),
    };
    stop_typing(&live);
    let Ok(bot) = bots::get(core, bot_id) else {
        return;
    };
    let roots = images::Roots {
        cwd: core.data_dir.join("bots").join(bot_id.to_string()),
        outputs: crate::agent::spill_dir(core, bot.thread_id),
    };
    let generated = images::generated(turn, &roots.outputs);
    if text.is_empty() && generated.is_empty() {
        return;
    }
    let core = core.clone();
    core.clone().spawn(async move {
        let Some(channel) = reply_channel(&core, bot_id) else {
            return;
        };
        let reply =
            tokio::task::spawn_blocking(move || images::prepare(&text, &generated, &roots, lang))
                .await;
        let reply = match reply {
            Ok(r) => r,
            Err(e) => return tracing::warn!("discord bot {bot_id} reply images: {e}"),
        };
        if let Err(e) = send_reply(&live, channel, &reply, lang).await {
            tracing::warn!("discord bot {bot_id} reply: {e:#}");
        }
    });
}

/// Posts new report cards (explanation and form) and quick forms (`ask_user`) where the conversation is,
/// once each.
async fn watch(core: Weak<Core>, mut rx: crate::events::Receiver) {
    let mut told = HashSet::new();
    loop {
        let event = match rx.recv().await {
            Ok(e) => e,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => break,
        };
        let Some(core) = core.upgrade() else { break };
        let (bot_id, notice) = match event {
            CoreEvent::ReportChanged {
                report_id,
                bot_id,
                status,
            } if status == "queued" && told.insert(report_id) => {
                (bot_id, report_notice(&core, report_id))
            }
            CoreEvent::FormChanged {
                form_id,
                bot_id,
                status,
            } if status == "open" && told.insert(-form_id) => (bot_id, form_notice(&core, form_id)),
            _ => continue,
        };
        let (Some(live), Some(notice)) = (live(&core, bot_id), notice) else {
            continue;
        };
        let Some(channel) = reply_channel(&core, bot_id) else {
            continue;
        };
        let lang = i18n::lang(&core);
        tokio::spawn(async move {
            if let Err(e) = send_text(&live, channel, &notice, lang).await {
                tracing::warn!("discord bot {bot_id} notice: {e:#}");
            }
        });
    }
}

/// The numbered questions with lettered options, then how to answer in words.
fn form_questions(f: &forms::Form, lang: Lang) -> String {
    let mut s = String::new();
    for (i, q) in f.questions.iter().enumerate() {
        s.push_str(&format!("\n\n**{}.** {}", i + 1, q.question.trim()));
        if q.multi && !q.options.is_empty() {
            s.push_str(&Msg::DiscordMulti.text(lang));
        }
        for (n, o) in q.options.iter().enumerate() {
            s.push_str(&format!("\n  {}) {o}", forms::option_letter(n)));
            if q.recommended.as_ref() == Some(o) {
                s.push_str(&Msg::DiscordRecommended.text(lang));
            }
        }
    }
    s.push_str("\n\n");
    s.push_str(&Msg::DiscordFormFooter.text(lang));
    s
}

/// The report card as Discord shows it: where it comes from, the task's explanation, then its form's
/// questions numbered and lettered (the same labels the bot reads in `forms::render_unanswered`, so "1はB"
/// means the same to both), then how to answer in words.
fn report_notice(core: &Core, report_id: i64) -> Option<String> {
    let e = reports::get(core, report_id).ok()?;
    let f = forms::get(core, e.form_id?).ok()?;
    Some(render_card_notice(&e, &f, i18n::lang(core)))
}

/// A quick form as Discord shows it: its heading, then the questions as a report card shows them. None for a
/// report's form (its card is posted instead).
fn form_notice(core: &Core, form_id: i64) -> Option<String> {
    let f = forms::get(core, form_id)
        .ok()
        .filter(|f| f.entry_id.is_none())?;
    let lang = i18n::lang(core);
    let mut s = Msg::DiscordFormWaiting {
        id: f.id,
        title: &f.title,
    }
    .text(lang);
    s.push_str(&form_questions(&f, lang));
    Some(s)
}

pub(crate) fn render_card_notice(e: &reports::Entry, f: &forms::Form, lang: Lang) -> String {
    let task = e.task_id.map(|id| match &e.task_title {
        Some(title) => format!("#{id} {title}"),
        None => format!("#{id}"),
    });
    let mut s = Msg::DiscordReportWaiting {
        id: e.id,
        task: task.as_deref(),
    }
    .text(lang);
    s.push_str("\n\n");
    s.push_str(e.body.card_text().trim());
    s.push_str(&form_questions(f, lang));
    s
}

/// Sends `text` (no images) as one reply, see `send_reply`.
async fn send_text(
    live: &Live,
    channel: Id<ChannelMarker>,
    text: &str,
    lang: Lang,
) -> anyhow::Result<()> {
    let reply = images::Reply {
        text: images::unmark(text),
        images: Vec::new(),
    };
    send_reply(live, channel, &reply, lang).await
}

/// Sends a reply: parts of at most 2,000 characters, each with the images it shows, or one Markdown file
/// with a caption when that takes more than `MAX_PARTS` messages (the images follow it). Images that
/// could not be uploaded (no Attach Files permission, too large) leave a one-line notice. Nobody is pinged.
async fn send_reply(
    live: &Live,
    channel: Id<ChannelMarker>,
    reply: &images::Reply,
    lang: Lang,
) -> anyhow::Result<()> {
    let _g = live.send.lock().await;
    let parts = images::parts(&reply.text, split::LIMIT);
    let mut lost = 0;
    if parts.len() > MAX_PARTS {
        let caption = Msg::DiscordLongReply.text(lang);
        let file = vec![Upload::from_bytes(
            "reply.md".into(),
            images::unmark(&reply.text).into_bytes(),
            1,
        )];
        match create(live, channel, &caption, file).await {
            Ok(()) => {
                let all: Vec<usize> = (0..reply.images.len()).collect();
                lost += send_part(live, channel, "", &all, &reply.images).await?;
                return images_lost(live, channel, lost, lang).await;
            }
            // No Attach Files permission in a server channel: fall back to messages.
            Err(e) => tracing::warn!("discord file reply: {e:#}"),
        }
    }
    for p in &parts {
        lost += send_part(live, channel, &p.content, &p.images, &reply.images).await?;
    }
    images_lost(live, channel, lost, lang).await
}

/// One part of a reply: its text with the first batch of its images, further batches after it. A batch
/// Discord refuses is dropped (the text is sent alone); returns how many images were dropped.
async fn send_part(
    live: &Live,
    channel: Id<ChannelMarker>,
    content: &str,
    which: &[usize],
    all: &[images::Image],
) -> anyhow::Result<usize> {
    let sizes: Vec<usize> = which.iter().map(|&i| all[i].data.len()).collect();
    let batches = images::batches(&sizes);
    if batches.is_empty() {
        if !content.is_empty() {
            create(live, channel, content, Vec::new()).await?;
        }
        return Ok(0);
    }
    let mut lost = 0;
    for (n, batch) in batches.iter().enumerate() {
        let text = if n == 0 { content } else { "" };
        let files = (batch.iter().enumerate())
            .map(|(k, &b)| {
                let img = &all[which[b]];
                Upload::from_bytes(img.name.clone(), img.data.clone(), k as u64 + 1)
            })
            .collect();
        if let Err(e) = create(live, channel, text, files).await {
            tracing::warn!("discord images: {e:#}");
            lost += batch.len();
            if !text.is_empty() {
                create(live, channel, text, Vec::new()).await?;
            }
        }
    }
    Ok(lost)
}

async fn images_lost(
    live: &Live,
    channel: Id<ChannelMarker>,
    n: usize,
    lang: Lang,
) -> anyhow::Result<()> {
    if n > 0 {
        create(
            live,
            channel,
            &Msg::DiscordImagesNotSent { n }.text(lang),
            Vec::new(),
        )
        .await?;
    }
    Ok(())
}

/// One message (text, attachments or both), retried; nobody is pinged.
async fn create(
    live: &Live,
    channel: Id<ChannelMarker>,
    content: &str,
    files: Vec<Upload>,
) -> anyhow::Result<()> {
    let none = AllowedMentions::default();
    retry(|| {
        let mut req = (live.http.create_message(channel)).allowed_mentions(Some(&none));
        if !files.is_empty() {
            req = req.attachments(&files);
        }
        if !content.is_empty() {
            req = req.content(content);
        }
        req
    })
    .await?;
    Ok(())
}

/// Retries network errors, 429 and 5xx with backoff (twilight-http already waits for known rate limits).
async fn retry<T, R>(mut request: impl FnMut() -> R) -> anyhow::Result<Response<T>>
where
    R: IntoFuture<Output = Result<Response<T>, twilight_http::Error>>,
{
    let mut wait = Duration::from_secs(1);
    let mut attempt = 1;
    loop {
        match request().await {
            Ok(r) => return Ok(r),
            Err(e) if attempt < SEND_ATTEMPTS && transient(&e) => {
                tokio::time::sleep(wait).await;
                wait *= 2;
                attempt += 1;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn unauthorized(e: &twilight_http::Error) -> bool {
    match e.kind() {
        ErrorType::Unauthorized => true,
        ErrorType::Response { status, .. } => status.get() == 401,
        _ => false,
    }
}

fn transient(e: &twilight_http::Error) -> bool {
    match e.kind() {
        ErrorType::RequestError | ErrorType::RequestTimedOut => true,
        ErrorType::Response { status, .. } => status.get() == 429 || status.is_server_error(),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
