//! OWNER: Platform. The entrance layer (design-platform-abstraction 4): what an entrance (`Platform`) hands core
//! (`Incoming`), the rules that sort it (`Audience`, `route`), the hook that sees it first (`InputHook`), and what
//! core sends back (`Address`, `Outgoing`). Core knows no Discord type: Discord's entrance is ioti-discord, which
//! registers itself here.
//!
//! In: `receive` drops the blocked, shows the hook each message, sorts the rest and runs the owner's built-in
//! commands. The main conversation's messages, with their images, go as one user input of the bot's thread (origin:
//! the entrance's name). A channel's (`Route::Channel`) are marked with who wrote them (`channel::mark`) and wait a
//! moment for the next ones (`WAIT`, at most `WAIT_MAX` after the first), then go together as one input of the
//! channel's conversation (`Setup::channel_thread`, design-multi-speaker 3.4). Messages only heard (`Route::Ambient`)
//! are kept in memory by channel (`HEARD_MAX`, `HEARD_FOR`) and go in, in the order they came, with the next input
//! of that channel's conversation (3.6). Only a message received as it was written may be answered
//! unasked (`reply_rate`): what the entrance read again after a reconnect (`Incoming::replayed`) is only heard.
//! Out: the main conversation answers where the owner last wrote (`main_reply_to`) while the newest user input of
//! its thread came from that entrance; a channel's conversation answers in its channel, as a reply to the newest
//! message of the turn when someone wrote there since, and says nothing for `channel::NO_REPLY`. The typing indicator
//! shows in each from the input until the thread is idle again.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use futures::future::BoxFuture;
use ioti_router::{Content, StopReason};
use serde::{Deserialize, Serialize};

use crate::i18n::{self, Msg};
use crate::turns::Taken;
use crate::{Core, CoreEvent, channel, reply, thread};

/// The setting holding, per bot id, where its main conversation answers (`ReplyTo`).
pub const MAIN_REPLY_KEY: &str = "main_reply_to";
const MAX_IMAGE_BYTES: u64 = 20 << 20;
/// Size budget of one image passed to the model (resized and re-encoded to fit).
const IMAGE_BUDGET: usize = 750 * 1024;
const DEFAULT_REPLY_RATE: u8 = 30;
/// How long a channel's messages wait for the next one after each (design-multi-speaker 3.4).
const WAIT: Duration = Duration::from_secs(3);
/// How long they wait at most after the first.
const WAIT_MAX: Duration = Duration::from_secs(15);
/// How many messages only heard a channel keeps (design-multi-speaker 3.6).
const HEARD_MAX: usize = 30;
/// How long they are kept, from when they were written (ms).
const HEARD_FOR: i64 = 2 * 3600 * 1000;

/// One message an entrance received.
#[derive(Clone, Debug, PartialEq)]
pub struct Incoming {
    /// The entrance's id of the message.
    pub id: String,
    pub at_ms: i64,
    pub channel: ChannelRef,
    pub author: Author,
    /// The text, without the bot's own mention.
    pub text: String,
    pub attachments: Vec<Attachment>,
    /// The message mentions the bot.
    pub mentioned: bool,
    /// The message replies to one of the bot's.
    pub reply_to_bot: bool,
    /// The entrance read it again (after a reconnect) instead of receiving it as it was written: it is never
    /// answered unasked, only heard (`receive`).
    pub replayed: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelRef {
    /// The server; None in a DM.
    pub group: Option<String>,
    /// The channel's id (a Discord thread's own): what `Audience::channels` is keyed by.
    pub id: String,
    /// What `threads.address` holds, made by the entrance to tell its connections apart; core never reads it.
    pub address: String,
    /// The parent channel of a Discord thread, whose rule applies when the thread has none.
    pub parent: Option<String>,
    /// `#name`, for the channel's prompt.
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Author {
    /// The entrance's user id.
    pub id: String,
    /// The name shown: the server nickname, else the display name, else the user name.
    pub name: String,
    /// The speaker table's id (the entrance keeps the table); 0 when the entrance did not register them.
    pub speaker: i64,
    /// The ids of the roles they hold (Discord's `@everyone` included); empty in a DM.
    pub roles: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Attachment {
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
    /// Where core fetches it.
    pub url: String,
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

/// Who the bot talks with on an entrance, and where (design-multi-speaker 6.1). The entrance keeps the settings
/// and returns them for each message (`Platform::audience`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Audience {
    pub owners: Vec<String>,
    pub blocked: Vec<String>,
    /// In a server that is not public, an owner's mention goes to the main conversation.
    pub owner_mentions: bool,
    /// The public servers.
    pub public_groups: Vec<String>,
    pub default_mode: Mode,
    /// By channel id.
    pub channels: HashMap<String, ChannelRule>,
    pub call_names: Vec<String>,
    /// Take DMs from people other than the owners.
    pub member_dms: bool,
    /// Some: whoever holds this role (`Author::roles`; the entrance fills it for a DM too) talks to the bot, and
    /// the owner rules (`owners`, `owner_mentions`, `public_groups`, `member_dms`) are not used. Every message
    /// goes to a channel's conversation (a DM is its user's own), never to the main one; `default_mode` and
    /// `channels` apply in every server; `mention` channels keep what they hear as `listen` ones do; `reply_rate`
    /// is rolled on every message, however old (`receive`).
    pub role: Option<i64>,
}

/// A public channel's own rule; what is missing falls back to the bot's defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelRule {
    pub mode: Option<Mode>,
    /// Percent chance of answering a message not aimed at the bot, in `listen` (default 30).
    pub reply_rate: Option<u8>,
}

/// Where core sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    /// The channel: `threads.address` for a channel's conversation, `main_reply_to` for the main one. Made by the
    /// entrance; core never reads it.
    pub channel: String,
    /// Reply to this message of the entrance.
    pub reply_to: Option<String>,
}

/// A reply to send: `text` marks where each file shows (`reply::mark`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outgoing {
    pub text: String,
    pub files: Vec<File>,
    /// Tools that actually started in this turn, in execution order.
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct File {
    pub name: String,
    pub data: Vec<u8>,
}

/// A channel entrance, one per kind (the bot is an argument). The host registers it with `register`.
pub trait Platform: Send + Sync {
    /// The value of `threads.platform` and `events.origin`.
    fn name(&self) -> &'static str;
    /// The bot's rules (read for each message, so edits apply at once).
    fn audience(&self, bot_id: i64) -> Audience;
    /// The tool list a channel's conversation starts with.
    fn channel_tools(&self) -> &'static [&'static str];
    /// The bot is connected (or connecting).
    fn online(&self, bot_id: i64) -> bool;
    /// Sends the text and files; the entrance splits and retries.
    fn send<'a>(
        &'a self,
        bot_id: i64,
        to: &'a Address,
        out: Outgoing,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    /// Shows (`true`) or stops (`false`) the typing indicator; the entrance keeps it showing meanwhile.
    fn typing(&self, bot_id: i64, at: &Address, on: bool);
    /// The bot's name or avatar changed.
    fn bot_changed(&self, _bot_id: i64) {}
    /// The bot was deleted: its connection, token and settings go.
    fn bot_removed(&self, _bot_id: i64) {}
}

/// Sees each message of a person before the channel's mode and the owner list are looked at (so it works in any
/// channel, mentioned or not), after the entrance dropped bots' messages and the bot's own and core dropped the
/// blocked. Set once with `set_hook`; runs while the messages are taken, so keep it short (a long job spawns and
/// answers later with `send_text`).
pub trait InputHook: Send + Sync {
    /// `mode`: the channel's in a public server; None in a DM or another server.
    fn on_input(
        &self,
        bot_id: i64,
        platform: &str,
        msg: &Incoming,
        mode: Option<Mode>,
    ) -> HookResult;
}

#[derive(Clone, Debug, PartialEq)]
pub enum HookResult {
    /// Goes on as usual.
    Pass,
    /// The hook dealt with it: the message reaches neither the thread nor any buffer. `Some` is sent to the same
    /// channel through the normal send path.
    Handled(Option<String>),
}

/// The Core's entrances, the hook, the typing indicator each thread shows, and what the channels' messages and
/// replies wait for.
#[derive(Default)]
pub struct Platforms {
    list: Mutex<HashMap<&'static str, Arc<dyn Platform>>>,
    hook: OnceLock<Arc<dyn InputHook>>,
    /// By thread: the bot, the entrance and where the indicator shows.
    typing: Mutex<HashMap<i64, Typing>>,
    /// By thread: a channel's messages waiting to go in together (`WAIT`).
    waiting: Mutex<HashMap<i64, Waiting>>,
    /// By thread: the newest message of the inputs given to the conversation and not yet taken into a turn.
    given: Mutex<HashMap<i64, String>>,
    /// By thread: the newest message of the running turn's inputs (`turn_began`), what its reply refers to.
    turn_from: Mutex<HashMap<i64, String>>,
    /// Fixed destinations and tool subscriptions for turns in progress.
    deliveries: Mutex<HashMap<i64, TurnDelivery>>,
    /// By channel address: the newest message there, None once core sent there since.
    newest: Mutex<HashMap<String, Option<String>>>,
    /// By bot and channel address: the messages only heard there (`Route::Ambient`), oldest first.
    heard: Mutex<HashMap<(i64, String), Vec<Heard>>>,
    /// The tests' (`WAIT`, `WAIT_MAX`).
    #[cfg(test)]
    waits: Mutex<Option<(Duration, Duration)>>,
}

type Typing = (i64, Arc<dyn Platform>, Address);

struct TurnDelivery {
    target: (Arc<dyn Platform>, Address),
    events: crate::events::Receiver,
}

pub(crate) fn capture_turn(core: &Core, thread_id: i64, channel: Option<&thread::Channel>) {
    let target = core
        .connection_of(thread_id)
        .and_then(|bot_id| match channel {
            Some(ch) => get(core, &ch.platform).map(|p| {
                (
                    p,
                    Address {
                        channel: ch.address.clone(),
                        reply_to: None,
                    },
                )
            }),
            None if core.main_thread(bot_id).ok() == Some(thread_id) => reply_target(core, bot_id),
            None => None,
        });
    let mut deliveries = core.platforms.deliveries.lock().unwrap();
    deliveries.remove(&thread_id);
    if let Some(target) = target {
        deliveries.insert(
            thread_id,
            TurnDelivery {
                target,
                events: core.events.subscribe(),
            },
        );
    }
}

pub(crate) fn discard_delivery(core: &Core, thread_id: i64) {
    core.platforms.deliveries.lock().unwrap().remove(&thread_id);
}

#[allow(clippy::type_complexity)]
fn take_delivery(
    core: &Core,
    thread_id: i64,
) -> (Option<(Arc<dyn Platform>, Address)>, Vec<ToolCall>) {
    let Some(mut delivery) = core.platforms.deliveries.lock().unwrap().remove(&thread_id) else {
        return (None, Vec::new());
    };
    let mut calls = Vec::new();
    loop {
        match delivery.events.try_recv() {
            Ok(CoreEvent::ToolStarted {
                thread_id: id,
                name,
                arguments,
            }) if id == thread_id => calls.push(ToolCall { name, arguments }),
            Ok(_) | Err(crate::events::TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    (Some(delivery.target), calls)
}

/// Registers an entrance (one per name; a later one replaces it).
pub fn register(core: &Core, platform: Arc<dyn Platform>) {
    let name = platform.name();
    core.platforms.list.lock().unwrap().insert(name, platform);
}

/// The registered entrance called `name`.
pub fn get(core: &Core, name: &str) -> Option<Arc<dyn Platform>> {
    core.platforms.list.lock().unwrap().get(name).cloned()
}

fn all(core: &Core) -> Vec<Arc<dyn Platform>> {
    core.platforms
        .list
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect()
}

/// Installs the hook (the first call wins). The ioti app installs none.
pub fn set_hook(core: &Core, hook: Arc<dyn InputHook>) {
    let _ = core.platforms.hook.set(hook);
}

/// The bot's name or avatar changed in the app.
pub fn bot_changed(core: &Core, bot_id: i64) {
    for p in all(core) {
        p.bot_changed(bot_id);
    }
}

/// The bot was deleted: the entrances drop what they keep, and its main reply channel goes.
pub fn bot_removed(core: &Core, bot_id: i64) {
    for p in all(core) {
        p.bot_removed(bot_id);
    }
    set_main_reply_to(core, bot_id, None);
    (core.platforms.heard.lock().unwrap()).retain(|(bot, _), _| *bot != bot_id);
}

/// The main conversation's thread of the bot (`Core::main_thread`).
fn main_thread(core: &Core, bot_id: i64) -> anyhow::Result<i64> {
    core.main_thread(bot_id)
}

// ---- the main conversation's reply channel ------------------------------------------------------------------

/// Where a bot's main conversation answers: the entrance and the channel the owner last wrote from there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyTo {
    pub platform: String,
    pub channel: String,
}

/// Serializes read-modify-write of `main_reply_to`.
static REPLY_TO: Mutex<()> = Mutex::new(());

fn reply_map(core: &Core) -> HashMap<String, ReplyTo> {
    match core.db.setting::<HashMap<String, ReplyTo>>(MAIN_REPLY_KEY) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            tracing::warn!("setting {MAIN_REPLY_KEY}: {e:#}");
            HashMap::new()
        }
    }
}

/// The channel the bot's main conversation answers in, whatever wrote last.
pub fn main_reply_to(core: &Core, bot_id: i64) -> Option<ReplyTo> {
    reply_map(core).remove(&bot_id.to_string())
}

/// Sets (or with None drops) the channel the bot's main conversation answers in.
pub fn set_main_reply_to(core: &Core, bot_id: i64, to: Option<ReplyTo>) {
    let _g = REPLY_TO.lock().unwrap();
    let mut m = reply_map(core);
    let key = bot_id.to_string();
    if m.get(&key) == to.as_ref() {
        return;
    }
    match to {
        Some(t) => m.insert(key, t),
        None => m.remove(&key),
    };
    if let Err(e) = core.db.set_setting(MAIN_REPLY_KEY, &m) {
        tracing::warn!("main reply channel of bot {bot_id}: {e:#}");
    }
}

/// Where the main conversation answers: the channel the owner last wrote from, when the newest user input of the
/// bot's thread came from that entrance (a message typed in the app takes the conversation back).
fn reply_target(core: &Core, bot_id: i64) -> Option<(Arc<dyn Platform>, Address)> {
    let thread_id = main_thread(core, bot_id).ok()?;
    let (origin, _) = thread::last_user_input(core, thread_id).ok()??;
    let to = main_reply_to(core, bot_id)?;
    if origin != to.platform {
        return None;
    }
    let p = get(core, &to.platform)?;
    Some((
        p,
        Address {
            channel: to.channel,
            reply_to: None,
        },
    ))
}

/// The conversation is on an entrance now: the bot is connected there and the owner last wrote there.
pub fn away(core: &Core, bot_id: i64) -> bool {
    reply_target(core, bot_id).is_some_and(|(p, _)| p.online(bot_id))
}

/// Where the main conversation answers while it is away (`away`): the entrance's name and the address.
pub fn main_address(core: &Core, bot_id: i64) -> Option<(&'static str, Address)> {
    let (p, at) = reply_target(core, bot_id)?;
    p.online(bot_id).then(|| (p.name(), at))
}

/// Sends `text` as the bot to `to`, like a reply of its main conversation (split, nobody pinged, local images and
/// `.html` links attached). For a hook's later answers.
pub async fn send_text(
    core: &Core,
    bot_id: i64,
    platform: &str,
    to: &Address,
    text: &str,
) -> anyhow::Result<()> {
    let p = get(core, platform).ok_or_else(|| anyhow::anyhow!("no entrance `{platform}`"))?;
    let thread_id = main_thread(core, bot_id).ok();
    let cwd = thread_id
        .and_then(|t| core.turn_setup(t).ok())
        .map_or_else(|| core.data_dir.clone(), |s| s.cwd);
    let outputs = thread_id.map_or_else(
        || core.data_dir.clone(),
        |t| crate::agent::spill_dir(core, t),
    );
    let roots = reply::Roots::new(cwd, outputs, core.image_roots());
    let (text, lang) = (text.to_string(), i18n::lang(core));
    let reply =
        tokio::task::spawn_blocking(move || reply::prepare(&text, &[], &roots, lang)).await?;
    let out = Outgoing {
        text: reply.text,
        files: (reply.images.into_iter())
            .map(|i| File {
                name: i.name,
                data: i.data,
            })
            .collect(),
        tool_calls: Vec::new(),
    };
    p.send(bot_id, to, out).await
}

async fn send_plain(
    p: &Arc<dyn Platform>,
    bot_id: i64,
    to: &Address,
    text: &str,
) -> anyhow::Result<()> {
    let out = Outgoing {
        text: reply::unmark(text),
        files: Vec::new(),
        tool_calls: Vec::new(),
    };
    p.send(bot_id, to, out).await
}

// ---- in ---------------------------------------------------------------------------------------------------

/// A channel: a server channel, or the DM of a non-owner (design-multi-speaker 2.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelKey {
    pub group: Option<String>,
    pub id: String,
}

/// Where a message goes (design-multi-speaker 6.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Route {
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

fn listed(list: &[String], id: &str) -> bool {
    list.iter().any(|u| u.trim() == id)
}

/// The channel's own rule, else its parent's (a Discord thread).
fn rule<'a>(aud: &'a Audience, ch: &ChannelRef) -> Option<&'a ChannelRule> {
    (aud.channels.get(&ch.id)).or_else(|| ch.parent.as_ref().and_then(|p| aud.channels.get(p)))
}

/// The mode of a channel of a public server; None when the server is not public (or in a DM).
fn channel_mode(aud: &Audience, ch: &ChannelRef) -> Option<Mode> {
    let group = ch.group.as_deref()?;
    if aud.role.is_none() && !aud.public_groups.iter().any(|g| g.trim() == group) {
        return None;
    }
    Some(
        rule(aud, ch)
            .and_then(|c| c.mode)
            .unwrap_or(aud.default_mode),
    )
}

/// The bot's mention, a reply to the bot, or a message starting with one of its call names.
fn addressed(aud: &Audience, m: &Incoming) -> bool {
    m.mentioned
        || m.reply_to_bot
        || aud
            .call_names
            .iter()
            .map(|n| n.trim())
            .any(|n| !n.is_empty() && m.text.trim_start().starts_with(n))
}

/// `roll` is a number in 0..100 drawn for this message (`reply_rate` is compared with it; `u8::MAX` never answers).
pub(crate) fn route(aud: &Audience, m: &Incoming, roll: u8) -> Route {
    if listed(&aud.blocked, &m.author.id) {
        return Route::Ignore;
    }
    if let Some(role) = aud.role
        && !m.author.roles.contains(&role)
    {
        return Route::Ignore;
    }
    let owner = listed(&aud.owners, &m.author.id);
    let channel = ChannelKey {
        group: m.channel.group.clone(),
        id: m.channel.id.clone(),
    };
    if m.channel.group.is_none() {
        return if aud.role.is_some() {
            Route::Channel {
                channel,
                addressed: true,
            }
        } else if owner {
            Route::Main
        } else if aud.member_dms {
            Route::Channel {
                channel,
                addressed: true,
            }
        } else {
            Route::Ignore
        };
    }
    let Some(mode) = channel_mode(aud, &m.channel) else {
        return if owner && aud.owner_mentions && m.mentioned {
            Route::Main
        } else {
            Route::Ignore
        };
    };
    let to_bot = addressed(aud, m);
    match mode {
        Mode::Off => Route::Ignore,
        _ if to_bot => Route::Channel {
            channel,
            addressed: true,
        },
        Mode::Mention if aud.role.is_some() => Route::Ambient(channel),
        Mode::Mention => Route::Ignore,
        Mode::Listen => {
            let rate = rule(aud, &m.channel)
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

/// Some(reply) when the hook handled `m`.
fn hooked(
    core: &Core,
    aud: &Audience,
    bot_id: i64,
    platform: &str,
    m: &Incoming,
) -> Option<Option<String>> {
    let hook = core.platforms.hook.get()?;
    match hook.on_input(bot_id, platform, m, channel_mode(aud, &m.channel)) {
        HookResult::Pass => None,
        HookResult::Handled(reply) => Some(reply),
    }
}

fn is_image(a: &Attachment) -> bool {
    match &a.mime {
        Some(t) => t.starts_with("image/"),
        None => {
            let name = a.name.to_ascii_lowercase();
            [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .any(|e| name.ends_with(e))
        }
    }
}

/// Where a conversation's received attachments are saved, under its working directory.
const UPLOAD_DIR: &str = ".user_uploaded";
/// The largest attachment fetched to be saved.
const MAX_ATTACHMENT_BYTES: u64 = 100 << 20;

/// What one attachment adds to a message: its line (always for a file, for an image once it is saved), its image
/// for the model (`images_ok`), and whether an image could not go to the model. It is fetched once, saved under
/// `uploads` and read as an image from the same bytes.
async fn take_attachment(
    a: &Attachment,
    uploads: Option<&Path>,
    images_ok: bool,
) -> (Option<String>, Option<Content>, bool) {
    let image = is_image(a);
    let (saved, img) = fetch_attachment(a, uploads, image && images_ok).await;
    let head = format!("[attachment {} ({} bytes)", a.name, a.size);
    let line = match (saved, image) {
        // Signed CDN links stay readable for about a day; the bot can fetch them.
        (Some(s), false) => Some(format!("{head} saved: {UPLOAD_DIR}/{s}] {}", a.url)),
        (Some(s), true) => Some(format!("{head} saved: {UPLOAD_DIR}/{s}]")),
        (None, false) => Some(format!("{head}] {}", a.url)),
        (None, true) => None,
    };
    let skipped = image && img.is_none();
    (line, img, skipped)
}

/// Fetches `a` when it is to be saved in `uploads` or read as an image (`want_image`): the name it was saved
/// under, and the image.
async fn fetch_attachment(
    a: &Attachment,
    uploads: Option<&Path>,
    want_image: bool,
) -> (Option<String>, Option<Content>) {
    let want_image = want_image && a.size <= MAX_IMAGE_BYTES;
    if (uploads.is_none() && !want_image) || a.size > MAX_ATTACHMENT_BYTES {
        return (None, None);
    }
    let bytes = match download(&a.url).await {
        Ok(b) if b.len() as u64 <= MAX_ATTACHMENT_BYTES => b,
        Ok(_) => return (None, None),
        Err(e) => {
            tracing::warn!("attachment {}: {e:#}", a.name);
            return (None, None);
        }
    };
    let want_image = want_image && bytes.len() as u64 <= MAX_IMAGE_BYTES;
    let (uploads, name) = (uploads.map(Path::to_path_buf), a.name.clone());
    tokio::task::spawn_blocking(move || {
        let saved = uploads.and_then(|d| match save_upload(&d, &name, &bytes) {
            Ok(saved) => Some(saved),
            Err(e) => {
                tracing::warn!("saving attachment {name} in {}: {e:#}", d.display());
                None
            }
        });
        let img = want_image
            .then(|| ioti_web::fetch::binary::resize_image(&bytes, IMAGE_BUDGET))
            .flatten()
            .map(|img| Content::Image {
                mime_type: img.mime_type,
                data: base64::engine::general_purpose::STANDARD.encode(img.buffer),
            });
        (saved, img)
    })
    .await
    .unwrap_or((None, None))
}

async fn download(url: &str) -> anyhow::Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let resp = client.get(url).send().await?.error_for_status()?;
    Ok(resp.bytes().await?.into())
}

/// Writes `bytes` in `dir` (made when missing) as `name` made safe (`upload_name`), numbered (`a-1.txt`) when that
/// name is taken; returns the name written.
fn save_upload(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<String> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    let name = upload_name(name);
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name.as_str(), ""),
    };
    let mut n = 0;
    loop {
        let candidate = match n {
            0 => name.clone(),
            _ => format!("{stem}-{n}{ext}"),
        };
        let path = dir.join(&candidate);
        match std::fs::File::create_new(&path) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(bytes) {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// An attachment's name as a file name: its last path part, without control characters and leading dots (no
/// `..`), or `attachment` when nothing is left.
fn upload_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim().trim_start_matches('.').trim();
    match clean {
        "" => "attachment".into(),
        c => c.into(),
    }
}

/// The channel `m` came from, to answer there.
fn here(m: &Incoming) -> Address {
    Address {
        channel: m.channel.address.clone(),
        reply_to: None,
    }
}

/// Takes the messages the entrance `platform` received for the bot, in arrival order (one call for what a
/// reconnect read again). The entrance already dropped bots' messages, the bot's own, other kinds than plain
/// messages and replies, and what it passed before.
pub async fn receive(
    core: &Arc<Core>,
    bot_id: i64,
    platform: &str,
    batch: Vec<Incoming>,
) -> anyhow::Result<()> {
    let p = get(core, platform).ok_or_else(|| anyhow::anyhow!("no entrance `{platform}`"))?;
    let aud = p.audience(bot_id);
    let thread_id = main_thread(core, bot_id)?;
    let images_ok = takes_images(core, thread_id);
    let uploads = uploads(core, thread_id);
    let lang = i18n::lang(core);
    let mut content = Vec::new();
    let mut commands = Vec::new();
    let (mut skipped, mut last) = (0, None);
    for m in &batch {
        note_newest(core, m);
        // The hook sees every message of a person, before the channel's mode and the owner list.
        if listed(&aud.blocked, &m.author.id) {
            continue;
        }
        if let Some(reply) = hooked(core, &aud, bot_id, platform, m) {
            if let Some(text) = reply
                && let Err(e) = say(core, &p, bot_id, &here(m), &text).await
            {
                tracing::warn!("{platform} bot {bot_id} hook reply: {e:#}");
            }
            continue;
        }
        // A message read again is only heard, whatever its time; one received as it was written rolls `reply_rate`.
        let roll = if !m.replayed {
            rand::random_range(0..100)
        } else {
            u8::MAX
        };
        match route(&aud, m, roll) {
            Route::Main => {}
            Route::Channel { addressed, .. } => {
                if let Err(e) = to_channel(core, bot_id, &p, &aud, m, addressed).await {
                    tracing::warn!("{platform} bot {bot_id} channel {}: {e:#}", m.channel.id);
                }
                continue;
            }
            Route::Ambient(_) => {
                hear(core, bot_id, m);
                continue;
            }
            Route::Ignore => continue,
        }
        last = Some(m);
        // A built-in command (`/compact`, slash.rs) runs on its own and is answered here; it is not a message.
        if let Some((b, args)) = crate::slash::builtin(&m.text) {
            commands.push((b, args.to_string(), here(m)));
            continue;
        }
        if !m.text.is_empty() {
            content.push(Content::Text {
                text: m.text.clone(),
            });
        }
        for a in &m.attachments {
            let (line, img, skip) = take_attachment(a, uploads.as_deref(), images_ok).await;
            if let Some(text) = line {
                content.push(Content::Text { text });
            }
            content.extend(img);
            if skip {
                skipped += 1;
            }
        }
    }
    let Some(last) = last else { return Ok(()) };
    let at = here(last);
    set_main_reply_to(
        core,
        bot_id,
        Some(ReplyTo {
            platform: p.name().into(),
            channel: at.channel.clone(),
        }),
    );
    if skipped > 0 {
        let notice = Msg::DiscordImagesSkipped {
            n: skipped,
            unsupported: !images_ok,
        }
        .text(lang);
        if let Err(e) = send_plain(&p, bot_id, &at, &notice).await {
            tracing::warn!("{platform} bot {bot_id} notice: {e:#}");
        }
    }
    for (b, args, to) in commands {
        // The owner's message to the default conversation (`Route::Main`): `/tool` goes to its thread.
        let cx = crate::slash::CommandCx::owner_in(thread_id);
        spawn_command(core, &p, bot_id, cx, b, args, to);
    }
    if content.is_empty() {
        return Ok(());
    }
    typing_on(core, thread_id, bot_id, &p, &at);
    if let Err(e) = crate::turns::send_user_input(core, thread_id, content, p.name()) {
        typing_off(core, thread_id);
        // A skill that is not there or switched off (`/skill:<name>`): say so where the user wrote.
        if let Err(e) = send_plain(&p, bot_id, &at, &format!("{e:#}")).await {
            tracing::warn!("{platform} bot {bot_id} notice: {e:#}");
        }
        return Err(e);
    }
    Ok(())
}

/// Runs the owner's built-in command `b` in `cx` on its own and answers it at `to`.
fn spawn_command(
    core: &Arc<Core>,
    p: &Arc<dyn Platform>,
    bot_id: i64,
    cx: crate::slash::CommandCx,
    b: crate::slash::Builtin,
    args: String,
    to: Address,
) {
    let (core, p) = (core.clone(), p.clone());
    tokio::spawn(async move {
        let text = run_command(&core, &cx, b, &args).await;
        if let Err(e) = say(&core, &p, bot_id, &to, &text).await {
            tracing::warn!("{} bot {bot_id} command answer: {e:#}", p.name());
        }
    });
}

/// Runs the built-in command `b` in `cx` and returns what to answer: its result, or its error.
pub async fn run_command(
    core: &Arc<Core>,
    cx: &crate::slash::CommandCx,
    b: crate::slash::Builtin,
    args: &str,
) -> String {
    let lang = i18n::lang(core);
    if b.app_only() {
        return Msg::SlashAppOnly { name: b.name() }.text(lang);
    }
    match crate::slash::run(core, cx, b, args).await {
        Ok(done) => crate::slash::done_text(&done, lang),
        Err(e) => format!("/{}: {e:#}", b.name()),
    }
}

/// The conversation a command given through the entrance's own command surface (Discord's application commands)
/// runs in: the one of `channel` (made when there is none yet), or the bot's main conversation when None.
pub fn command_cx(
    core: &Core,
    bot_id: i64,
    platform: &str,
    channel: Option<&ChannelRef>,
) -> anyhow::Result<crate::slash::CommandCx> {
    let thread_id = match channel {
        None => main_thread(core, bot_id)?,
        Some(c) => {
            let p =
                get(core, platform).ok_or_else(|| anyhow::anyhow!("no entrance `{platform}`"))?;
            let ch = thread::Channel {
                platform: platform.into(),
                address: c.address.clone(),
                label: label(c),
            };
            let initial: Vec<String> = p.channel_tools().iter().map(|s| s.to_string()).collect();
            let t = core.channel_thread(bot_id, &ch, &initial)?;
            thread::link_channel(core, t, bot_id)?;
            t
        }
    };
    Ok(crate::slash::CommandCx::owner_in(thread_id))
}

/// Whether the model of the conversation on `thread_id` reads images.
fn takes_images(core: &Core, thread_id: i64) -> bool {
    core.turn_setup(thread_id)
        .ok()
        .and_then(|s| core.catalog.get(&s.model))
        .is_some_and(|m| m.input.iter().any(|i| i == "image"))
}

/// Where the attachments of the conversation on `thread_id` are saved (`UPLOAD_DIR` in its working directory).
fn uploads(core: &Core, thread_id: i64) -> Option<std::path::PathBuf> {
    core.turn_setup(thread_id)
        .ok()
        .map(|s| s.cwd.join(UPLOAD_DIR))
}

/// Sends `text` like `send_plain`, noting that core spoke last at `to` (the reply to a channel then refers to the
/// message it answers).
async fn say(
    core: &Core,
    p: &Arc<dyn Platform>,
    bot_id: i64,
    to: &Address,
    text: &str,
) -> anyhow::Result<()> {
    spoke(core, &to.channel);
    send_plain(p, bot_id, to, text).await
}

// ---- channels -----------------------------------------------------------------------------------------------

/// A channel's messages waiting to go in together.
struct Waiting {
    bot_id: i64,
    platform: Arc<dyn Platform>,
    at: Address,
    said: Vec<Said>,
    first: tokio::time::Instant,
    due: tokio::time::Instant,
}

/// One message in a channel as the conversation takes it.
struct Said {
    id: String,
    /// When it arrived (`arrival`).
    n: u64,
    speaker: Option<i64>,
    /// Its mark (`channel::mark`), then its images.
    content: Vec<Content>,
}

/// A message only heard in a channel: its mark, with its attachments (images too) as lines.
struct Heard {
    n: u64,
    at_ms: i64,
    text: String,
}

/// A number that grows with each message a channel's conversation takes, to put them in the order they came.
fn arrival() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Keeps `m` (`Route::Ambient`) for the next input of its channel's conversation, the newest `HEARD_MAX`.
fn hear(core: &Core, bot_id: i64, m: &Incoming) {
    let mut text = m.text.clone();
    for a in &m.attachments {
        text.push_str(&format!(
            "\n[attachment {} ({} bytes)] {}",
            a.name, a.size, a.url
        ));
    }
    if text.trim().is_empty() {
        return;
    }
    let heard = Heard {
        n: arrival(),
        at_ms: m.at_ms,
        text: channel::mark(&m.author.name, m.author.speaker, m.at_ms, false, &text),
    };
    let mut all = core.platforms.heard.lock().unwrap();
    let list = all.entry((bot_id, m.channel.address.clone())).or_default();
    list.push(heard);
    let over = list.len().saturating_sub(HEARD_MAX);
    list.drain(..over);
}

/// Takes what was only heard in the channel `address` within `HEARD_FOR`.
fn take_heard(core: &Core, bot_id: i64, address: &str) -> Vec<Heard> {
    let mut all = core.platforms.heard.lock().unwrap();
    let list = all
        .remove(&(bot_id, address.to_string()))
        .unwrap_or_default();
    let since = crate::now_ms() - HEARD_FOR;
    list.into_iter().filter(|h| h.at_ms >= since).collect()
}

fn note_newest(core: &Core, m: &Incoming) {
    let mut newest = core.platforms.newest.lock().unwrap();
    newest.insert(m.channel.address.clone(), Some(m.id.clone()));
}

fn spoke(core: &Core, address: &str) {
    let mut newest = core.platforms.newest.lock().unwrap();
    newest.insert(address.to_string(), None);
}

/// The channel's name in its conversation's prompt.
fn label(ch: &ChannelRef) -> String {
    match (&ch.group, ch.name.trim()) {
        (None, _) => "a direct message".into(),
        (Some(_), "") => format!("#{}", ch.id),
        (Some(_), name) if name.starts_with('#') => name.into(),
        (Some(_), name) => format!("#{name}"),
    }
}

fn waits(_core: &Core) -> (Duration, Duration) {
    #[cfg(test)]
    if let Some(w) = *_core.platforms.waits.lock().unwrap() {
        return w;
    }
    (WAIT, WAIT_MAX)
}

/// A message of a channel (`Route::Channel`; `addressed`: aimed at the bot) to its conversation: the owner's
/// built-in command runs there and is answered; anything else is marked with who wrote it and waits for the next
/// messages (`wait`).
async fn to_channel(
    core: &Arc<Core>,
    bot_id: i64,
    p: &Arc<dyn Platform>,
    aud: &Audience,
    m: &Incoming,
    addressed: bool,
) -> anyhow::Result<()> {
    let ch = thread::Channel {
        platform: p.name().into(),
        address: m.channel.address.clone(),
        label: label(&m.channel),
    };
    let initial: Vec<String> = p.channel_tools().iter().map(|s| s.to_string()).collect();
    let thread_id = core.channel_thread(bot_id, &ch, &initial)?;
    thread::link_channel(core, thread_id, bot_id)?;
    // Whoever holds the role is no owner: a `/` message is a message like any other.
    let owner = aud.role.is_none() && listed(&aud.owners, &m.author.id);
    let at = here(m);
    if owner && let Some((b, args)) = crate::slash::builtin(&m.text) {
        let cx = crate::slash::CommandCx::owner_in(thread_id);
        spawn_command(core, p, bot_id, cx, b, args.to_string(), at);
        return Ok(());
    }
    let mut text = match crate::slash::expand_in_channel(core, thread_id, owner, &m.text) {
        Ok(t) => t,
        // The owner's skill is not there or switched off: say so where they wrote.
        Err(e) => return say(core, p, bot_id, &at, &e).await,
    };
    let images_ok = takes_images(core, thread_id);
    let uploads = uploads(core, thread_id);
    let (mut images, mut skipped) = (Vec::new(), 0);
    for a in &m.attachments {
        let (line, img, skip) = take_attachment(a, uploads.as_deref(), images_ok).await;
        if let Some(line) = line {
            text.push('\n');
            text.push_str(&line);
        }
        images.extend(img);
        if skip {
            skipped += 1;
        }
    }
    if skipped > 0 {
        let notice = Msg::DiscordImagesSkipped {
            n: skipped,
            unsupported: !images_ok,
        }
        .text(i18n::lang(core));
        say(core, p, bot_id, &at, &notice).await?;
    }
    if text.trim().is_empty() && images.is_empty() {
        return Ok(());
    }
    let speaker = m.author.speaker;
    let mut content = vec![Content::Text {
        text: channel::mark(&m.author.name, speaker, m.at_ms, addressed, &text),
    }];
    content.extend(images);
    let said = Said {
        id: m.id.clone(),
        n: arrival(),
        speaker: (speaker > 0).then_some(speaker),
        content,
    };
    wait(core, thread_id, bot_id, p, at, said);
    Ok(())
}

/// Holds `said` for the conversation on `thread_id` until no message came there for `WAIT` (at most `WAIT_MAX`
/// after the first), then gives the messages held as one input (`give`).
fn wait(
    core: &Arc<Core>,
    thread_id: i64,
    bot_id: i64,
    p: &Arc<dyn Platform>,
    at: Address,
    said: Said,
) {
    let (short, max) = waits(core);
    let now = tokio::time::Instant::now();
    let mut all = core.platforms.waiting.lock().unwrap();
    if let Some(w) = all.get_mut(&thread_id) {
        w.said.push(said);
        w.due = (now + short).min(w.first + max);
        return;
    }
    let w = Waiting {
        bot_id,
        platform: p.clone(),
        at,
        said: vec![said],
        first: now,
        due: now + short.min(max),
    };
    all.insert(thread_id, w);
    let core = core.clone();
    core.clone().spawn(async move {
        loop {
            let due = match core.platforms.waiting.lock().unwrap().get(&thread_id) {
                Some(w) => w.due,
                None => return,
            };
            tokio::time::sleep_until(due).await;
            let ready = {
                let mut all = core.platforms.waiting.lock().unwrap();
                match all.get(&thread_id) {
                    Some(w) if w.due <= tokio::time::Instant::now() => all.remove(&thread_id),
                    _ => None,
                }
            };
            if let Some(w) = ready {
                return give(&core, thread_id, w).await;
            }
        }
    });
}

/// The held messages of a channel as one input of its conversation (design-multi-speaker 3.2, 3.4), with what was only heard there since the last input (3.6), all in the order
/// they came; past the day's limit the channel is told so once.
async fn give(core: &Arc<Core>, thread_id: i64, w: Waiting) {
    let said = w.said;
    let Some(last) = said.last() else { return };
    let (speaker, from) = (last.speaker, last.id.clone());
    let heard = take_heard(core, w.bot_id, &w.at.channel).into_iter();
    let mut all: Vec<(u64, Vec<Content>)> = heard
        .map(|h| (h.n, vec![Content::Text { text: h.text }]))
        .chain(said.into_iter().map(|s| (s.n, s.content)))
        .collect();
    all.sort_by_key(|(n, _)| *n);
    let mut content: Vec<Content> = Vec::new();
    for c in all.into_iter().flat_map(|(_, c)| c) {
        match (content.last_mut(), c) {
            (Some(Content::Text { text }), Content::Text { text: more }) => {
                text.push('\n');
                text.push_str(&more);
            }
            (_, c) => content.push(c),
        }
    }
    let given = core.platforms.given.lock().unwrap().insert(thread_id, from);
    typing_on(core, thread_id, w.bot_id, &w.platform, &w.at);
    let taken = crate::turns::send_channel_input(core, thread_id, content, speaker);
    if !matches!(taken, Ok(Taken::Queued)) {
        typing_off(core, thread_id);
        let mut all = core.platforms.given.lock().unwrap();
        match given {
            Some(g) => all.insert(thread_id, g),
            None => all.remove(&thread_id),
        };
    }
    let name = w.platform.name();
    match taken {
        Ok(_) => {}
        Err(e) => tracing::warn!("{name} bot {} channel input: {e:#}", w.bot_id),
    }
}

/// A turn of the conversation with a channel on `thread_id` begins (`turns::run_turn`): its reply refers to the
/// newest message given to it since the last turn.
pub(crate) fn turn_began(core: &Core, thread_id: i64) {
    let from = core.platforms.given.lock().unwrap().remove(&thread_id);
    let mut turn_from = core.platforms.turn_from.lock().unwrap();
    match from {
        Some(f) => turn_from.insert(thread_id, f),
        None => turn_from.remove(&thread_id),
    };
}

/// Sends the ended turn of a channel's conversation to its captured destination.
pub(crate) fn channel_turn_ended(
    core: &Arc<Core>,
    thread_id: i64,
    result: Option<(&str, StopReason)>,
    turn: &[ioti_router::Message],
) {
    let from = core.platforms.turn_from.lock().unwrap().remove(&thread_id);
    let (target, tool_calls) = take_delivery(core, thread_id);
    // Another input waits: the indicator goes on for the next turn.
    if crate::turns::status(core, thread_id).ok().as_deref() != Some("waiting") {
        typing_off(core, thread_id);
    }
    let text = match result {
        None | Some((_, StopReason::Aborted)) => String::new(),
        Some((answer, _)) if channel::is_no_reply(answer.trim()) => String::new(),
        Some((answer, _)) => answer.trim().to_string(),
    };
    let (Some((p, mut at)), Some(bot_id)) = (target, core.connection_of(thread_id)) else {
        return;
    };
    let Ok(setup) = core.turn_setup(thread_id) else {
        return;
    };
    let roots = reply::Roots::new(
        setup.cwd,
        crate::agent::spill_dir(core, thread_id),
        core.image_roots(),
    );
    let generated = if matches!(result, None | Some((_, StopReason::Aborted))) {
        Vec::new()
    } else {
        reply::generated(turn, &roots.outputs)
    };
    if text.is_empty() && generated.is_empty() && tool_calls.is_empty() {
        return;
    }
    let newest = core
        .platforms
        .newest
        .lock()
        .unwrap()
        .get(&at.channel)
        .cloned();
    at.reply_to = from.filter(|f| newest != Some(Some(f.clone())));
    spoke(core, &at.channel);
    let lang = i18n::lang(core);
    core.spawn(async move {
        if !p.online(bot_id) {
            return;
        }
        let reply = tokio::task::spawn_blocking(move || {
            reply::prepare_public(&text, &generated, &roots, lang)
        })
        .await;
        let reply = match reply {
            Ok(r) => r,
            Err(e) => return tracing::warn!("{} bot {bot_id} reply images: {e}", p.name()),
        };
        let out = Outgoing {
            text: reply.text,
            files: (reply.images.into_iter())
                .map(|i| File {
                    name: i.name,
                    data: i.data,
                })
                .collect(),
            tool_calls,
        };
        if let Err(e) = p.send(bot_id, &at, out).await {
            tracing::warn!("{} bot {bot_id} channel reply: {e:#}", p.name());
        }
    });
}

// ---- typing -------------------------------------------------------------------------------------------------

fn typing_on(core: &Core, thread_id: i64, bot_id: i64, p: &Arc<dyn Platform>, at: &Address) {
    p.typing(bot_id, at, true);
    let entry = (bot_id, p.clone(), at.clone());
    core.platforms
        .typing
        .lock()
        .unwrap()
        .insert(thread_id, entry);
}

fn typing_off(core: &Core, thread_id: i64) {
    let entry = core.platforms.typing.lock().unwrap().remove(&thread_id);
    if let Some((bot_id, p, at)) = entry {
        p.typing(bot_id, &at, false);
    }
}

/// The thread's queue changed state (`turns::Handle::set_status`): an idle or blocked thread works no more, so its
/// typing indicator stops (the turn ended without a reply there, was stopped in the app, or never started).
pub(crate) fn status_changed(core: &Core, thread_id: i64, status: &str) {
    if matches!(status, "idle" | "blocked") {
        typing_off(core, thread_id);
    }
}

// ---- out ------------------------------------------------------------------------------------------------------

/// Sends the ended turn of a main conversation to its captured destination.
pub fn turn_ended(
    core: &Arc<Core>,
    bot_id: i64,
    result: Option<(&str, StopReason)>,
    turn: &[ioti_router::Message],
) {
    let aborted = matches!(result, Some((_, StopReason::Aborted)));
    let Ok(thread_id) = main_thread(core, bot_id) else {
        return;
    };
    if !matches!(thread::channel(core, thread_id), Ok(None)) {
        return;
    }
    let (target, tool_calls) = take_delivery(core, thread_id);
    let Some((p, at)) = target else { return };
    let lang = i18n::lang(core);
    let failed = || Msg::DiscordTurnFailed.text(lang);
    let text = match result {
        Some((_, StopReason::Aborted)) => String::new(),
        Some((answer, StopReason::Error))
            if !answer.trim().is_empty() && !channel::is_no_reply(answer.trim()) =>
        {
            format!("{}\n\n{}", answer.trim(), failed())
        }
        Some((_, StopReason::Error)) | None => failed(),
        Some((answer, _)) if channel::is_no_reply(answer.trim()) => String::new(),
        Some((answer, _)) => answer.trim().to_string(),
    };
    typing_off(core, thread_id);
    let Ok(setup) = core.turn_setup(thread_id) else {
        return;
    };
    let roots = reply::Roots::new(
        setup.cwd,
        crate::agent::spill_dir(core, thread_id),
        core.image_roots(),
    );
    let generated = if aborted {
        Vec::new()
    } else {
        reply::generated(turn, &roots.outputs)
    };
    if text.is_empty() && generated.is_empty() && tool_calls.is_empty() {
        return;
    }
    if aborted && tool_calls.is_empty() {
        return;
    }
    core.spawn(async move {
        if !p.online(bot_id) {
            return;
        }
        let reply =
            tokio::task::spawn_blocking(move || reply::prepare(&text, &generated, &roots, lang))
                .await;
        let reply = match reply {
            Ok(r) => r,
            Err(e) => return tracing::warn!("{} bot {bot_id} reply images: {e}", p.name()),
        };
        let out = Outgoing {
            text: reply.text,
            files: (reply.images.into_iter())
                .map(|i| File {
                    name: i.name,
                    data: i.data,
                })
                .collect(),
            tool_calls,
        };
        if let Err(e) = p.send(bot_id, &at, out).await {
            tracing::warn!("{} bot {bot_id} reply: {e:#}", p.name());
        }
    });
}

#[cfg(test)]
mod tests;
