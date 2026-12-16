//! OWNER: Discord. Discord's entrance (`ioti_core::platform::Platform`, design-platform-abstraction): a bot with its
//! own Discord bot token talks in Discord under its own name and avatar. Core knows no Discord type.
//!
//! A host opens its Core with `SCHEMA` (the speaker table), calls `register` before any turn runs (the entrance, the
//! scope kinds `speaker` and `discord_role`, and the host's `Connections`), then `start` (the connections).
//!
//! - Token: in the credential store (`AuthStore`: Keychain in release builds, auth.json in debug) as the
//!   API key of provider `discord-bot-<bot id>`. Checked with Discord before it is stored.
//! - `discord_bots` setting (UI): per bot id, `allowed_users` (Discord user ids; the application owner is
//!   filled in when the token is saved), `server_mentions` (also answer an owner's @mention in a server channel;
//!   DMs always work) and the public-server settings (`guilds`, `default_mode`, `channels`, `call_names`,
//!   `member_dms`, `blocked_users`) and `role` (a role id: whoever holds it talks, in DMs and in every server, and
//!   the owner settings are not used, design-multi-speaker 6.2.1). Read per message and handed to core as its `Audience`, so edits apply at once.
//! - `discord_state` setting (internal, ids only): per bot, the newest message passed to core (overall and of each
//!   channel written in within `CATCH_UP_MAX_AGE_MS`), whether the first DM was sent and the profile last synced.
//!
//! In: each message of a person (not of a bot, not the bot's own, a plain message or a reply, newer than the last
//! one passed) becomes an `Incoming`: the text without the bot's mention, its attachments, whether it mentions or
//! replies to the bot, the author's name, speaker (`speakers`) and roles, and in a public server the channel's name
//! and a Discord thread's parent (`channel_info`). Core (`platform::receive`) sorts it.
//! Out: what core sends (`Platform::send`) is split to 2,000 characters, each part with the images it shows
//! (`images`), or sent as one Markdown file when it takes more than `MAX_PARTS` messages; nobody is pinged. A reply
//! to a message (`Address::reply_to`) refers to it from its first message. The typing indicator shows in each
//! channel while core says so.
//! Connection: twilight-gateway keeps the session (heartbeats, resume, reconnects with backoff) and
//! twilight-http waits out rate limits; sends retry network errors, 429 and 5xx. After a new session (app
//! start, a long sleep) messages written meanwhile in the main conversation's channel and in the channels with a
//! conversation are fetched once, each from its own mark (`catch_up`).

mod commands;
mod images;
mod rest;
pub use commands::{HostCall, HostCommand, HostOption, OptionKind, add_command};
pub use rest::{
    Button, ButtonHandler, ButtonPress, ButtonReply, ButtonStyle, ComponentRow, HostChannel,
    HostGuild, HostMember, HostMessage, Rest, SelectMenu, SelectOption, add_button_handler, rest,
};
pub mod roles;
pub mod speakers;
mod split;
mod tool_history;

pub use speakers::SCHEMA;

use std::collections::{HashMap, HashSet};
use std::future::IntoFuture;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::future::BoxFuture;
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
use twilight_model::channel::Message as DMessage;
use twilight_model::channel::message::{AllowedMentions, MessageType};
use twilight_model::http::attachment::Attachment as Upload;
use twilight_model::id::Id;
use twilight_model::id::marker::{
    ApplicationMarker, ChannelMarker, GuildMarker, MessageMarker, UserMarker,
};
use twilight_model::oauth::Application;

use ioti_core::i18n::{self, Lang, Msg};
use ioti_core::platform::{
    self, Address, Audience, ChannelRule, Incoming, Mode, Outgoing, Platform,
};
use ioti_core::{Core, CoreEvent, now_ms, reply};

/// The entrance's name: `threads.platform`, `speakers.platform` and the origin of what it passes.
pub const NAME: &str = "discord";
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
/// The channels' conversations read again after a reconnect: at most this many, the latest written in first.
const CATCH_UP_CHANNELS: usize = 10;
/// A reply needing more messages than this goes as one Markdown file.
const MAX_PARTS: usize = 8;
const SEND_ATTEMPTS: u32 = 4;

/// Credential store provider id holding the bot's Discord token.
pub fn token_key(bot_id: i64) -> String {
    format!("discord-bot-{bot_id}")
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
    "conversation_search",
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
    /// The Discord role id whose holders may talk to the bot, in DMs and in every server it is in. Set: this
    /// replaces the owner rules above (`allowed_users`, `server_mentions`, `guilds`, `member_dms`): every
    /// conversation is a channel's (a DM is the user's own), there is no main conversation, `default_mode`,
    /// `channels` and `call_names` apply to every server, what is only heard is kept in `mention` channels too,
    /// `reply_rate` is used on every message and MESSAGE_CONTENT is always asked for. Unset: the owner rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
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
            role: None,
        }
    }
}

impl BotConfig {
    /// `role` as an id; None when unset or not a number.
    fn role_id(&self) -> Option<i64> {
        self.role.as_deref()?.trim().parse().ok()
    }

    /// What a public channel does with messages: its own mode, else `default_mode` (a Discord thread's parent is not
    /// looked at).
    pub fn channel_mode(&self, channel_id: &str) -> Mode {
        (self.channels.get(channel_id))
            .and_then(|c| c.mode)
            .unwrap_or(self.default_mode)
    }

    /// The settings as core reads them.
    pub fn audience(&self) -> Audience {
        Audience {
            owners: self.owners.clone(),
            blocked: self.blocked_users.clone(),
            owner_mentions: self.server_mentions,
            public_groups: self.guilds.clone(),
            default_mode: self.default_mode,
            channels: (self.channels.iter())
                .map(|(id, c)| {
                    let rule = ChannelRule {
                        mode: c.mode,
                        reply_rate: c.reply_rate,
                    };
                    (id.clone(), rule)
                })
                .collect(),
            call_names: self.call_names.clone(),
            member_dms: self.member_dms,
            role: self.role_id(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BotState {
    /// Where the user last wrote from, before core kept it (`platform::main_reply_to`): copied there once and
    /// dropped (`register`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_id: Option<u64>,
    /// The newest message passed to core (snowflakes grow with time, across channels).
    #[serde(default)]
    last_message_id: Option<u64>,
    /// By channel id: the newest message passed from there, for the channels written in within
    /// `CATCH_UP_MAX_AGE_MS` (a reconnect reads each again from its own mark).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    channels: HashMap<String, ChannelMark>,
    #[serde(default)]
    greeted: bool,
    /// Hash of the name and avatar last set on the Discord bot user.
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct ChannelMark {
    last_message_id: u64,
}

/// When a Discord id (a snowflake) was made, in unix ms.
fn snowflake_ms(id: u64) -> i64 {
    (id >> 22) as i64 + 1_420_070_400_000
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

/// Changes the settings of one channel of the bot (`BotConfig::channels`, the same setting the app edits), at once:
/// the next message is routed by it. `mode` Off ignores the channel, Mention answers what is aimed at the bot,
/// Listen also answers `reply_rate` percent of the rest. A bot without a role that has no `listen` channel has no
/// MESSAGE_CONTENT intent, which is asked for when connecting: a new `listen` channel needs a reconnect there.
pub fn set_channel(
    core: &Core,
    bot_id: i64,
    channel_id: &str,
    f: impl FnOnce(&mut ChannelConfig),
) -> anyhow::Result<()> {
    edit::<BotConfig>(core, CONFIG_KEY, bot_id, |c| {
        let cfg = c.get_or_insert_default();
        f(cfg.channels.entry(channel_id.to_string()).or_default());
    })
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
    /// The servers the bot is in now (a DM's author is looked up in them, `dm_roles`).
    guilds: Mutex<HashSet<Id<GuildMarker>>>,
    /// By channel: the typing indicator showing there.
    typing: Mutex<HashMap<Id<ChannelMarker>, CancellationToken>>,
    /// By channel: its name and the parent of a Discord thread (`channel_info`), as read once per session.
    channels: tokio::sync::Mutex<HashMap<Id<ChannelMarker>, ChannelInfo>>,
    /// Keeps the parts of one reply together and replies in order.
    send: tokio::sync::Mutex<()>,
    greet: tokio::sync::Mutex<()>,
    /// Messages for `take`; true: read again by `catch_up` (`Incoming::replayed`).
    inbox: mpsc::UnboundedSender<(Vec<DMessage>, bool)>,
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

/// What the host tells Discord about its connections (the ioti app: its bots): connection `id` is the
/// `bot_id` of `platform::Platform`, its main conversation is `Core::main_thread`.
pub trait Connections: Send + Sync {
    /// Every connection, in order.
    fn ids(&self, core: &Core) -> anyhow::Result<Vec<i64>>;
    /// The name and image of connection `id` on Discord; Err when there is no such connection.
    fn profile(&self, core: &Core, id: i64) -> anyhow::Result<Profile>;
}

/// A connection's name and image (a `data:` URI; empty: initials).
pub struct Profile {
    pub name: String,
    pub avatar: String,
}

/// The host's `Connections` on a Core (`Core::state`), set by `register`.
#[derive(Default)]
struct Host(std::sync::OnceLock<Arc<dyn Connections>>);

fn connections(core: &Core) -> anyhow::Result<Arc<dyn Connections>> {
    (core.state::<Host>().0.get().cloned())
        .ok_or_else(|| anyhow::anyhow!("discord: no connections registered"))
}

fn profile(core: &Core, id: i64) -> anyhow::Result<Profile> {
    connections(core)?.profile(core, id)
}

/// Registers Discord's entrance and its scope kinds (`speaker`, `discord_role`) and the host's `connections` on a
/// new Core, before any turn runs; moves the reply channel of the main conversations into core's keeping once.
/// `start` connects.
pub fn register(core: &Arc<Core>, connections: Arc<dyn Connections>) {
    let _ = core.state::<Host>().0.set(connections);
    platform::register(
        core,
        Arc::new(Discord {
            core: Arc::downgrade(core),
        }),
    );
    for kind in [
        Arc::new(speakers::SpeakerScope) as Arc<dyn ioti_core::scopes::ScopeKind>,
        Arc::new(roles::RoleScope),
    ] {
        if core.scopes.get(kind.name()).is_none()
            && let Err(e) = core.scopes.register(kind)
        {
            tracing::warn!("discord: {e:#}");
        }
    }
    let old: Vec<(i64, u64)> = (map::<BotState>(core, STATE_KEY).into_iter())
        .filter_map(|(bot, s)| Some((bot.parse().ok()?, s.channel_id?)))
        .collect();
    for (bot_id, channel) in old {
        if platform::main_reply_to(core, bot_id).is_none() {
            let to = platform::ReplyTo {
                platform: NAME.into(),
                channel: address(bot_id, channel),
            };
            platform::set_main_reply_to(core, bot_id, Some(to));
        }
        edit_state(core, bot_id, |s| s.channel_id = None);
    }
}

/// `threads.address` and the reply channel of a Discord channel: the connection (the bot) and the channel id.
fn address(bot_id: i64, channel: u64) -> String {
    format!("{bot_id}/{channel}")
}

/// The channel of an address (`address`).
fn channel_of(to: &Address) -> anyhow::Result<Id<ChannelMarker>> {
    let id = to.channel.rsplit('/').next().unwrap_or_default();
    id.parse()
        .ok()
        .and_then(Id::new_checked)
        .ok_or_else(|| anyhow::anyhow!("not a Discord channel: {}", to.channel))
}

/// The Discord message of an `Incoming::id`.
fn message_id(id: &str) -> Option<Id<MessageMarker>> {
    id.parse().ok().and_then(Id::new_checked)
}

/// Connects every bot that has a token.
pub fn start(core: Arc<Core>) {
    core.clone().spawn(async move {
        let ids = connections(&core).and_then(|c| c.ids(&core));
        for id in ids.unwrap_or_default() {
            connect(&core, id).await;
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
        guilds: Mutex::default(),
        typing: Mutex::default(),
        channels: tokio::sync::Mutex::default(),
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
    let intents = intents(&config(core, bot_id));
    tokio::spawn(run(Arc::downgrade(core), live, token, intents));
}

fn disconnect(core: &Core, bot_id: i64) {
    let old = CONNS.lock().unwrap().remove(&conn_key(core, bot_id));
    if let Some(l) = old {
        l.cancel.cancel();
        stop_typing(&l, None);
        core.emit(CoreEvent::DiscordChanged { bot_id });
    }
}

/// Checks `token` with Discord, stores it, lets the application owner in when nobody is allowed yet, and
/// connects. A token Discord refuses is not stored.
pub async fn set_token(core: &Arc<Core>, bot_id: i64, token: &str) -> anyhow::Result<Status> {
    profile(core, bot_id)?;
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
fn forget_bot(core: &Core, bot_id: i64) {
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
        "https://discord.com/oauth2/authorize?client_id={app}&scope=bot%20applications.commands&permissions={PERMISSIONS}"
    )
}

/// Close codes after which Discord will not take the session back.
fn close_reason(code: u16) -> String {
    match code {
        4004 => {
            "Discord refused the token (it was reset or is wrong). Paste the current token again."
                .into()
        }
        4013 => format!("Discord refused the requested intents (close code {code})."),
        // Asked for only with a `listen` channel or call names (`intents`).
        4014 => format!(
            "Discord refused the Message Content intent (close code {code}). Turn on Message Content Intent \
             for the bot in the Discord Developer Portal, or remove the listen channels and call names."
        ),
        _ => format!("Discord closed the connection (close code {code})."),
    }
}

/// The intents to connect with: the content of messages not aimed at the bot (the privileged MESSAGE_CONTENT) always
/// when `role` is set (every channel keeps what it hears), else only for a `listen` channel of a public server or
/// call names, which read them (design-multi-speaker 6.3). Without it Discord still sends the content of DMs and of
/// messages mentioning the bot. Read when connecting.
fn intents(cfg: &BotConfig) -> Intents {
    let base = Intents::DIRECT_MESSAGES | Intents::GUILD_MESSAGES | Intents::GUILDS;
    let listen = !cfg.guilds.is_empty()
        && (cfg.default_mode == Mode::Listen
            || cfg.channels.values().any(|c| c.mode == Some(Mode::Listen)));
    let names = cfg.call_names.iter().any(|n| !n.trim().is_empty());
    if cfg.role_id().is_some() || listen || names {
        base | Intents::MESSAGE_CONTENT
    } else {
        base
    }
}

async fn run(core: Weak<Core>, live: Arc<Live>, token: String, intents: Intents) {
    let mut shard = Shard::new(ShardId::ONE, token, intents);
    let wanted = EventTypeFlags::READY
        | EventTypeFlags::RESUMED
        | EventTypeFlags::GUILD_CREATE
        | EventTypeFlags::GUILD_DELETE
        | EventTypeFlags::MESSAGE_CREATE
        | EventTypeFlags::INTERACTION_CREATE
        | EventTypeFlags::ROLE_DELETE;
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
                let n = {
                    let mut guilds = live.guilds.lock().unwrap();
                    *guilds = r.guilds.iter().map(|g| g.id).collect();
                    guilds.len()
                };
                set_status(&core, &live, |s| {
                    s.state = "online".into();
                    s.user = Some(r.user.name.clone());
                    s.invite_url = Some(invite_url(r.application.id));
                    s.guilds = n;
                    s.error = None;
                });
                let live = live.clone();
                let app = r.application.id;
                tokio::spawn(async move {
                    commands::register_commands(&core, &live, app).await;
                    after_ready(&core, &live).await
                });
            }
            Event::Resumed => set_status(&core, &live, |s| {
                s.state = "online".into();
                s.error = None;
            }),
            Event::GuildCreate(g) => {
                let n = {
                    let mut guilds = live.guilds.lock().unwrap();
                    guilds.insert(g.id());
                    guilds.len()
                };
                set_status(&core, &live, |s| s.guilds = n);
                let live = live.clone();
                tokio::spawn(async move { greet(&core, &live).await });
            }
            Event::GuildDelete(g) => {
                let n = {
                    let mut guilds = live.guilds.lock().unwrap();
                    guilds.remove(&g.id);
                    guilds.len()
                };
                set_status(&core, &live, |s| s.guilds = n);
            }
            Event::InteractionCreate(i) => {
                tokio::spawn(commands::interaction(core.clone(), live.clone(), i.0));
            }
            Event::MessageCreate(m) => {
                let _ = live.inbox.send((vec![m.message], false));
            }
            // What is kept about the role, and its tool list, go with it (design-crate-split 5.7.4).
            Event::RoleDelete(r) => roles::deleted(&core, r.role_id.get()),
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
    // Names and threads may have changed while the session was down.
    live.channels.lock().await.clear();
    let cfg = config(core, live.bot_id);
    if cfg.owners.is_empty() && cfg.role_id().is_none() {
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
    let Ok(bot) = profile(core, live.bot_id) else {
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
    let cfg = config(core, live.bot_id);
    if state(core, live.bot_id).greeted
        || live.status.lock().unwrap().guilds == 0
        || cfg.role_id().is_some()
    {
        return;
    }
    let first = cfg.owners.into_iter().next();
    let Some(user) = first
        .and_then(|u| u.trim().parse().ok())
        .and_then(Id::new_checked)
    else {
        return;
    };
    let Ok(bot) = profile(core, live.bot_id) else {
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
        anyhow::Ok(())
    }
    .await;
    match sent {
        Ok(_) => edit_state(core, live.bot_id, |s| s.greeted = true),
        Err(e) => {
            tracing::warn!("discord bot {} first DM: {e:#}", live.bot_id);
            set_status(core, live, |s| {
                s.error = Some(format!("Could not send the first DM: {e:#}"))
            });
        }
    }
}

/// After a new session: messages written while the connection was down in the main conversation's channel and in
/// the channels with a conversation of the bot, each read from the newest message passed from it.
async fn catch_up(core: &Arc<Core>, live: &Live) {
    let st = state(core, live.bot_id);
    let main = (platform::main_reply_to(core, live.bot_id))
        .filter(|to| to.platform == NAME)
        .and_then(|to| {
            channel_of(&Address {
                channel: to.channel,
                reply_to: None,
            })
            .ok()
        });
    let mark = |c: Id<ChannelMarker>| {
        (st.channels.get(&c.to_string()))
            .map(|m| m.last_message_id)
            .or(st.last_message_id)
    };
    let mut reads: Vec<(Id<ChannelMarker>, u64)> =
        main.and_then(|c| Some((c, mark(c)?))).into_iter().collect();
    let mut channels: Vec<(Id<ChannelMarker>, u64)> = (st.channels.iter())
        .filter_map(|(c, m)| Some((c.parse().ok().and_then(Id::new_checked)?, m.last_message_id)))
        .filter(|(c, _)| Some(*c) != main)
        .filter(|(c, _)| {
            let ch = ioti_core::thread::Channel {
                platform: NAME.into(),
                address: address(live.bot_id, c.get()),
                label: String::new(),
            };
            matches!(ioti_core::thread::find_channel(core, &ch), Ok(Some(_)))
        })
        .collect();
    channels.sort_by_key(|(_, m)| std::cmp::Reverse(*m));
    reads.extend(channels.into_iter().take(CATCH_UP_CHANNELS));
    let cutoff = now_ms() - CATCH_UP_MAX_AGE_MS;
    for (channel, after) in reads {
        let Some(after) = Id::new_checked(after) else {
            continue;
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
            Err(e) => {
                tracing::warn!("discord bot {} catch up {channel}: {e:#}", live.bot_id);
                continue;
            }
        };
        missed.retain(|m| m.timestamp.as_micros() / 1000 >= cutoff);
        missed.sort_by_key(|m| m.id);
        if !missed.is_empty() {
            let _ = live.inbox.send((missed, true));
        }
    }
}

// ---- in ---------------------------------------------------------------------------------------------

/// Passes messages in arrival order (image downloads must not reorder them).
async fn inbox(
    core: Weak<Core>,
    live: Arc<Live>,
    mut rx: mpsc::UnboundedReceiver<(Vec<DMessage>, bool)>,
) {
    while let Some((batch, replayed)) = rx.recv().await {
        let Some(core) = core.upgrade() else { break };
        if live.cancel.is_cancelled() {
            break;
        }
        if let Err(e) = take(&core, &live, batch, replayed).await {
            tracing::warn!("discord bot {} message: {e:#}", live.bot_id);
        }
    }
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

/// A message core may see: a person's (not a bot's, not the bot's own), a plain message or a reply.
fn passes(m: &DMessage, me: Option<Id<UserMarker>>) -> bool {
    !m.author.bot
        && Some(m.author.id) != me
        && matches!(m.kind, MessageType::Regular | MessageType::Reply)
}

/// `m` as core takes it, from `speaker` (the speaker table's id, 0 when not registered).
fn incoming(bot_id: i64, me: Option<Id<UserMarker>>, m: &DMessage, speaker: i64) -> Incoming {
    let mentioned = me.is_some_and(|me| m.mentions.iter().any(|u| u.id == me));
    let reply_to_bot = (m.referenced_message.as_ref()).is_some_and(|r| Some(r.author.id) == me);
    let nick = m.member.as_ref().and_then(|p| p.nick.clone());
    let name = (nick.or_else(|| m.author.global_name.clone()))
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| m.author.name.clone());
    Incoming {
        id: m.id.to_string(),
        at_ms: m.timestamp.as_micros() / 1000,
        channel: platform::ChannelRef {
            group: m.guild_id.map(|g| g.to_string()),
            id: m.channel_id.to_string(),
            address: address(bot_id, m.channel_id.get()),
            parent: None,
            name: String::new(),
        },
        author: platform::Author {
            id: m.author.id.to_string(),
            name,
            speaker,
            roles: roles::of(m),
        },
        text: clean_text(m, me),
        attachments: (m.attachments.iter())
            .map(|a| platform::Attachment {
                name: a.filename.clone(),
                mime: a.content_type.clone(),
                size: a.size,
                url: a.url.clone(),
            })
            .collect(),
        mentioned,
        reply_to_bot,
        replayed: false,
    }
}

/// Whether the author goes in the speaker table: someone a conversation can hear (a DM, a public server, or a
/// message to the bot). The others of the servers the bot is in are not written down.
fn heard(cfg: &BotConfig, m: &Incoming) -> bool {
    if let Some(role) = cfg.role_id() {
        return m.author.roles.contains(&role);
    }
    m.mentioned
        || m.reply_to_bot
        || m.channel
            .group
            .as_ref()
            .is_none_or(|g| cfg.guilds.iter().any(|p| p.trim() == g))
}

/// The roles of a DM's author, which a DM does not carry: those they hold in the first server the bot is in where
/// they hold the configured role (`@everyone` included, as in `roles::of`); none when they hold it nowhere, are in
/// none of the servers, or Discord could not be asked.
async fn dm_roles(live: &Live, user: Id<UserMarker>, cfg: &BotConfig) -> Vec<i64> {
    let Some(role) = cfg.role_id() else {
        return Vec::new();
    };
    let guilds: Vec<_> = live.guilds.lock().unwrap().iter().copied().collect();
    for guild in guilds {
        let member =
            async { anyhow::Ok(live.http.guild_member(guild, user).await?.model().await?) };
        let Ok(member) = member.await else { continue };
        let mut roles: Vec<i64> = (member.roles.iter())
            .filter_map(|r| i64::try_from(r.get()).ok())
            .collect();
        if roles.contains(&role) {
            roles.extend(i64::try_from(guild.get()));
            return roles;
        }
    }
    Vec::new()
}

/// A channel's name and, for a Discord thread, its parent channel.
#[derive(Clone, Debug, Default, PartialEq)]
struct ChannelInfo {
    name: String,
    parent: Option<Id<ChannelMarker>>,
}

/// `channel`'s name and parent, read from Discord once per session (not kept when Discord could not be asked).
async fn channel_info(live: &Live, channel: Id<ChannelMarker>) -> ChannelInfo {
    let mut known = live.channels.lock().await;
    if let Some(info) = known.get(&channel) {
        return info.clone();
    }
    let read = async { anyhow::Ok(live.http.channel(channel).await?.model().await?) }.await;
    let info = match read {
        Ok(c) => ChannelInfo {
            name: c.name.unwrap_or_default(),
            // A channel's own parent is its category, which has no settings.
            parent: c.parent_id.filter(|_| c.kind.is_thread()),
        },
        Err(e) => {
            tracing::warn!("discord bot {} channel {channel}: {e:#}", live.bot_id);
            return ChannelInfo::default();
        }
    };
    known.insert(channel, info.clone());
    info
}

/// Passes the new messages of a person to core, noting the newest of each channel so a reconnect does not pass them
/// again. A message of a public server carries its channel's name and a Discord thread's parent.
async fn take(
    core: &Arc<Core>,
    live: &Arc<Live>,
    batch: Vec<DMessage>,
    replayed: bool,
) -> anyhow::Result<()> {
    let cfg = config(core, live.bot_id);
    let me = *live.me.lock().unwrap();
    let st = state(core, live.bot_id);
    let global = st.last_message_id.unwrap_or(0);
    let mut passed = Vec::new();
    let mut newest = None;
    let mut marks: HashMap<String, u64> = HashMap::new();
    for m in &batch {
        let channel = m.channel_id.to_string();
        let seen = (st.channels.get(&channel)).map_or(global, |c| c.last_message_id);
        if m.id.get() <= seen || !passes(m, me) {
            continue;
        }
        newest = newest.max(Some(m.id.get()));
        let mark = marks.entry(channel).or_default();
        *mark = (*mark).max(m.id.get());
        let mut msg = incoming(live.bot_id, me, m, 0);
        msg.replayed = replayed;
        if cfg.role_id().is_some() && m.guild_id.is_none() {
            msg.author.roles = dm_roles(live, m.author.id, &cfg).await;
        }
        if heard(&cfg, &msg) {
            match speakers::register(core, &msg.author.id, &msg.author.name) {
                Ok(id) => {
                    msg.author.speaker = id;
                    roles::seen(core, id, &msg.author.roles);
                }
                Err(e) => tracing::warn!("discord speaker {}: {e:#}", msg.author.id),
            }
        }
        let public = (msg.channel.group.as_ref())
            .is_some_and(|g| cfg.role_id().is_some() || cfg.guilds.iter().any(|p| p.trim() == g));
        if public {
            let info = channel_info(live, m.channel_id).await;
            if !info.name.is_empty() {
                msg.channel.name = format!("#{}", info.name);
            }
            msg.channel.parent = info.parent.map(|p| p.to_string());
        }
        passed.push(msg);
    }
    if newest.is_some() {
        let cutoff = now_ms() - CATCH_UP_MAX_AGE_MS;
        edit_state(core, live.bot_id, |s| {
            s.last_message_id = s.last_message_id.max(newest);
            for (c, id) in marks {
                let m = s.channels.entry(c).or_default();
                m.last_message_id = m.last_message_id.max(id);
            }
            s.channels
                .retain(|_, m| snowflake_ms(m.last_message_id) >= cutoff);
        });
    }
    if passed.is_empty() {
        return Ok(());
    }
    platform::receive(core, live.bot_id, NAME, passed).await
}

// ---- the entrance -----------------------------------------------------------------------------------

/// Discord's `Platform`: one per Core, the bot an argument.
struct Discord {
    core: Weak<Core>,
}

impl Platform for Discord {
    fn name(&self) -> &'static str {
        NAME
    }

    fn audience(&self, bot_id: i64) -> Audience {
        match self.core.upgrade() {
            Some(core) => config(&core, bot_id).audience(),
            None => Audience::default(),
        }
    }

    fn channel_tools(&self) -> &'static [&'static str] {
        CHANNEL_DEFAULT
    }

    fn online(&self, bot_id: i64) -> bool {
        self.core
            .upgrade()
            .is_some_and(|core| live(&core, bot_id).is_some())
    }

    fn send<'a>(
        &'a self,
        bot_id: i64,
        to: &'a Address,
        out: Outgoing,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let core = (self.core.upgrade()).ok_or_else(|| anyhow::anyhow!("the Core is gone"))?;
            let live = live(&core, bot_id)
                .ok_or_else(|| anyhow::anyhow!("bot {bot_id} is not connected to Discord"))?;
            let target = Target {
                channel: channel_of(to)?,
                reply: Mutex::new(to.reply_to.as_deref().and_then(message_id)),
            };
            send_reply(&live, &target, out, i18n::lang(&core)).await
        })
    }

    fn typing(&self, bot_id: i64, at: &Address, on: bool) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let Some(live) = live(&core, bot_id) else {
            return;
        };
        match (on, channel_of(at)) {
            (true, Ok(channel)) => start_typing(&core, &live, channel),
            (true, Err(e)) => tracing::warn!("discord typing: {e:#}"),
            (false, Ok(channel)) => stop_typing(&live, Some(channel)),
            (false, Err(_)) => {}
        }
    }

    fn bot_changed(&self, bot_id: i64) {
        if let Some(core) = self.core.upgrade() {
            bot_updated(&core, bot_id);
        }
    }

    fn bot_removed(&self, bot_id: i64) {
        if let Some(core) = self.core.upgrade() {
            forget_bot(&core, bot_id);
        }
    }
}

/// Shows the typing indicator in `channel` until core stops it (`Platform::typing`), at most `TYPING_MAX`.
fn start_typing(core: &Arc<Core>, live: &Arc<Live>, channel: Id<ChannelMarker>) {
    let token = CancellationToken::new();
    if let Some(old) = live.typing.lock().unwrap().insert(channel, token.clone()) {
        old.cancel();
    }
    let live = live.clone();
    core.spawn(async move {
        let started = Instant::now();
        while started.elapsed() < TYPING_MAX && !token.is_cancelled() {
            let _ = live.http.create_typing_trigger(channel).await;
            tokio::select! {
                _ = token.cancelled() => break,
                _ = tokio::time::sleep(TYPING_EVERY) => {}
            }
        }
    });
}

/// Stops the typing indicator in `channel` (None: everywhere).
fn stop_typing(live: &Live, channel: Option<Id<ChannelMarker>>) {
    let mut typing = live.typing.lock().unwrap();
    let stopped: Vec<CancellationToken> = match channel {
        Some(c) => typing.remove(&c).into_iter().collect(),
        None => typing.drain().map(|(_, t)| t).collect(),
    };
    for t in stopped {
        t.cancel();
    }
}

// ---- out --------------------------------------------------------------------------------------------

/// Sends `text` (no images) as one reply, see `send_reply`.
async fn send_text(
    live: &Live,
    channel: Id<ChannelMarker>,
    text: &str,
    lang: Lang,
) -> anyhow::Result<()> {
    let out = Outgoing {
        text: reply::unmark(text),
        files: Vec::new(),
        tool_calls: Vec::new(),
    };
    send_reply(live, &Target::new(channel), out, lang).await
}

/// Sends a reply: parts of at most 2,000 characters, each with the images it shows, or one Markdown file
/// with a caption when that takes more than `MAX_PARTS` messages (the images follow it). Images that
/// could not be uploaded (no Attach Files permission, too large) leave a one-line notice. Nobody is pinged.
async fn send_reply(live: &Live, to: &Target, out: Outgoing, lang: Lang) -> anyhow::Result<()> {
    let _g = live.send.lock().await;
    for line in tool_history::calls(lang, &out.tool_calls) {
        create(live, to, &line, Vec::new()).await?;
    }
    let parts = images::parts(&out.text, split::LIMIT);
    let files = images::fitted(out.files);
    let mut lost = files.iter().filter(|f| f.is_none()).count();
    if parts.len() > MAX_PARTS {
        let caption = Msg::DiscordLongReply.text(lang);
        let file = vec![Upload::from_bytes(
            "reply.md".into(),
            reply::unmark(&out.text).into_bytes(),
            1,
        )];
        match create(live, to, &caption, file).await {
            Ok(()) => {
                let all: Vec<usize> = (0..files.len()).collect();
                lost += send_part(live, to, "", &all, &files).await?;
                return images_lost(live, to, lost, lang).await;
            }
            // No Attach Files permission in a server channel: fall back to messages.
            Err(e) => tracing::warn!("discord file reply: {e:#}"),
        }
    }
    for p in &parts {
        lost += send_part(live, to, &p.content, &p.images, &files).await?;
    }
    images_lost(live, to, lost, lang).await
}

/// One part of a reply: its text with the first batch of its images, further batches after it. A batch
/// Discord refuses is dropped (the text is sent alone); returns how many images were dropped. Images that
/// could not be made to fit (None) are counted by the caller.
async fn send_part(
    live: &Live,
    to: &Target,
    content: &str,
    which: &[usize],
    all: &[Option<platform::File>],
) -> anyhow::Result<usize> {
    let which: Vec<&platform::File> = (which.iter())
        .filter_map(|&i| all.get(i).and_then(Option::as_ref))
        .collect();
    let sizes: Vec<usize> = which.iter().map(|f| f.data.len()).collect();
    let batches = images::batches(&sizes);
    if batches.is_empty() {
        if !content.is_empty() {
            create(live, to, content, Vec::new()).await?;
        }
        return Ok(0);
    }
    let mut lost = 0;
    for (n, batch) in batches.iter().enumerate() {
        let text = if n == 0 { content } else { "" };
        let files = (batch.iter().enumerate())
            .map(|(k, &b)| {
                let f = which[b];
                Upload::from_bytes(f.name.clone(), f.data.clone(), k as u64 + 1)
            })
            .collect();
        if let Err(e) = create(live, to, text, files).await {
            tracing::warn!("discord images: {e:#}");
            lost += batch.len();
            if !text.is_empty() {
                create(live, to, text, Vec::new()).await?;
            }
        }
    }
    Ok(lost)
}

async fn images_lost(live: &Live, to: &Target, n: usize, lang: Lang) -> anyhow::Result<()> {
    if n > 0 {
        create(
            live,
            to,
            &Msg::DiscordImagesNotSent { n }.text(lang),
            Vec::new(),
        )
        .await?;
    }
    Ok(())
}

/// Where a reply goes: the channel, and the message the first of its messages replies to (`Address::reply_to`).
struct Target {
    channel: Id<ChannelMarker>,
    reply: Mutex<Option<Id<MessageMarker>>>,
}

impl Target {
    fn new(channel: Id<ChannelMarker>) -> Self {
        Self {
            channel,
            reply: Mutex::new(None),
        }
    }
}

/// One message (text, attachments or both), retried; nobody is pinged (not even the author of the message it
/// replies to). The first message sent to `to` replies to its message, if any; one that is gone is no error.
async fn create(live: &Live, to: &Target, content: &str, files: Vec<Upload>) -> anyhow::Result<()> {
    let none = AllowedMentions::default();
    let reply = *to.reply.lock().unwrap();
    retry(|| {
        let mut req = (live.http.create_message(to.channel)).allowed_mentions(Some(&none));
        if let Some(m) = reply {
            req = req.reply(m).fail_if_not_exists(false);
        }
        if !files.is_empty() {
            req = req.attachments(&files);
        }
        if !content.is_empty() {
            req = req.content(content);
        }
        req
    })
    .await?;
    *to.reply.lock().unwrap() = None;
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
