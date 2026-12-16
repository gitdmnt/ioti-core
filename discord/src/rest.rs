//! OWNER: Discord. What a host command (`HostCall::rest`) does in Discord besides answering its interaction: roles
//! of members, the members of a guild, the bot's guilds and their channels, a channel's past messages, messages to
//! any channel, and messages with buttons and select menus. The presses come back
//! through `add_button_handler` (`commands::press`). `Rest` is cheap to clone and lives on after the command
//! answered (a timeout that edits the buttons away, a sentence that ends later); `rest` finds it again by bot id.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use twilight_model::channel::ChannelType;
use twilight_model::channel::message::component::{
    ActionRow, Button as DButton, ButtonStyle as DStyle, Component, SelectMenu as DSelect,
    SelectMenuOption, SelectMenuType,
};
use twilight_model::id::marker::{
    ChannelMarker, GuildMarker, MessageMarker, RoleMarker, UserMarker,
};

use super::*;

/// The Discord connection of a bot, for a host command. It looks the connection up at each call, so it keeps
/// working across reconnects. Every call returns an error when the bot is not connected or Discord refuses (missing
/// permission, a gone message), and waits out rate limits and transient errors as the entrance's own sends do.
#[derive(Clone)]
pub struct Rest {
    core: Weak<Core>,
    bot_id: i64,
}

/// The `Rest` of a bot (a host's start-up work, e.g. taking a role back after a restart, has no `HostCall`).
pub fn rest(core: &Arc<Core>, bot_id: i64) -> Rest {
    Rest {
        core: Arc::downgrade(core),
        bot_id,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonStyle {
    #[default]
    Primary,
    Secondary,
    Success,
    Danger,
}

/// A button. `custom_id` (at most 100 characters) comes back in `ButtonPress`; it is routed to the handler added
/// under the part before its first `:` (`add_button_handler`), so write `game:<id>:<move>`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Button {
    pub custom_id: String,
    pub label: String,
    pub style: ButtonStyle,
    pub disabled: bool,
}

/// A select menu of text options. `custom_id` is routed as a button's; the chosen values come in `ButtonPress::values`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectMenu {
    pub custom_id: String,
    pub placeholder: String,
    pub options: Vec<SelectOption>,
    pub disabled: bool,
}

/// An option of a select menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectOption {
    pub label: String,
    pub value: String,
    pub default: bool,
}

/// One action row of a message: up to five buttons, or one select menu (at most 25 options).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentRow {
    Buttons(Vec<Button>),
    Select(SelectMenu),
}

/// A guild the bot is in, as `Rest::guilds` returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostGuild {
    pub id: String,
    pub name: String,
}

/// A channel of a guild, as `Rest::channels` returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostChannel {
    pub id: String,
    pub name: String,
    pub text: bool,
    pub position: i32,
    pub parent_id: Option<String>,
}

/// A message of a channel, as `Rest::messages` returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMessage {
    pub id: String,
    pub author_id: String,
    /// The server nickname, else the display name, else the user name.
    pub author_name: String,
    pub author_is_bot: bool,
    pub content: String,
    pub timestamp_ms: i64,
}

/// A member of a guild, as `Rest::members` and `Rest::member` return it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMember {
    pub user_id: String,
    /// The server nickname, else the display name, else the user name.
    pub name: String,
    pub is_bot: bool,
    /// The ids of the roles the member has (not `@everyone`).
    pub roles: Vec<String>,
}

impl From<twilight_model::guild::Member> for HostMember {
    fn from(m: twilight_model::guild::Member) -> Self {
        HostMember {
            user_id: m.user.id.to_string(),
            name: (m.nick.clone())
                .or_else(|| m.user.global_name.clone())
                .unwrap_or_else(|| m.user.name.clone()),
            is_bot: m.user.bot,
            roles: m.roles.iter().map(|r| r.to_string()).collect(),
        }
    }
}

fn snowflake<M>(s: &str) -> anyhow::Result<Id<M>> {
    s.trim()
        .parse::<u64>()
        .ok()
        .and_then(Id::new_checked)
        .ok_or_else(|| anyhow::anyhow!("`{s}` is not a Discord id"))
}

/// One action row of the buttons, or none for no button.
pub(crate) fn buttons_row(buttons: &[Button]) -> Vec<ComponentRow> {
    (!buttons.is_empty())
        .then(|| ComponentRow::Buttons(buttons.to_vec()))
        .into_iter()
        .collect()
}

/// Discord's action rows of the rows (at most five).
pub(crate) fn rows(rows: &[ComponentRow]) -> anyhow::Result<Vec<Component>> {
    anyhow::ensure!(rows.len() <= 5, "a message holds at most 5 rows");
    let button = |b: &Button| {
        Component::Button(DButton {
            custom_id: Some(b.custom_id.clone()),
            disabled: b.disabled,
            emoji: None,
            id: None,
            label: Some(b.label.clone()),
            sku_id: None,
            style: match b.style {
                ButtonStyle::Primary => DStyle::Primary,
                ButtonStyle::Secondary => DStyle::Secondary,
                ButtonStyle::Success => DStyle::Success,
                ButtonStyle::Danger => DStyle::Danger,
            },
            url: None,
        })
    };
    let row = |r: &ComponentRow| {
        let components = match r {
            ComponentRow::Buttons(b) => {
                anyhow::ensure!((1..=5).contains(&b.len()), "a row holds 1 to 5 buttons");
                b.iter().map(button).collect()
            }
            ComponentRow::Select(s) => {
                anyhow::ensure!(
                    (1..=25).contains(&s.options.len()),
                    "a select menu holds 1 to 25 options"
                );
                vec![Component::SelectMenu(DSelect {
                    channel_types: None,
                    custom_id: s.custom_id.clone(),
                    default_values: None,
                    disabled: s.disabled,
                    id: None,
                    kind: SelectMenuType::Text,
                    max_values: None,
                    min_values: None,
                    options: Some(
                        (s.options.iter())
                            .map(|o| SelectMenuOption {
                                default: o.default,
                                description: None,
                                emoji: None,
                                label: o.label.clone(),
                                value: o.value.clone(),
                            })
                            .collect(),
                    ),
                    placeholder: (!s.placeholder.is_empty()).then(|| s.placeholder.clone()),
                    required: None,
                })]
            }
        };
        Ok(Component::ActionRow(ActionRow {
            components,
            id: None,
        }))
    };
    rows.iter().map(row).collect()
}

impl Rest {
    fn live(&self) -> anyhow::Result<Arc<Live>> {
        let core = (self.core.upgrade()).ok_or_else(|| anyhow::anyhow!("the Core is gone"))?;
        live(&core, self.bot_id)
            .ok_or_else(|| anyhow::anyhow!("bot {} is not connected to Discord", self.bot_id))
    }

    pub async fn add_role(&self, guild: &str, user: &str, role: &str) -> anyhow::Result<()> {
        let live = self.live()?;
        let (g, u, r): (Id<GuildMarker>, Id<UserMarker>, Id<RoleMarker>) =
            (snowflake(guild)?, snowflake(user)?, snowflake(role)?);
        retry(|| live.http.add_guild_member_role(g, u, r)).await?;
        Ok(())
    }

    pub async fn remove_role(&self, guild: &str, user: &str, role: &str) -> anyhow::Result<()> {
        let live = self.live()?;
        let (g, u, r): (Id<GuildMarker>, Id<UserMarker>, Id<RoleMarker>) =
            (snowflake(guild)?, snowflake(user)?, snowflake(role)?);
        retry(|| live.http.remove_guild_member_role(g, u, r)).await?;
        Ok(())
    }

    /// Up to `limit` (1 to 1000) members of the guild in ascending user id order, those after the user `after` if
    /// given: page through a large guild by passing the last `user_id` as `after` until fewer than `limit` come back.
    /// Discord answers this only when the bot's application has the privileged Server Members Intent turned on in
    /// the developer portal (otherwise this is an error); the gateway connection need not ask for it.
    pub async fn members(
        &self,
        guild: &str,
        limit: u16,
        after: Option<&str>,
    ) -> anyhow::Result<Vec<HostMember>> {
        let live = self.live()?;
        let g: Id<GuildMarker> = snowflake(guild)?;
        let after = after.map(snowflake::<UserMarker>).transpose()?;
        let limit = limit.clamp(1, 1000);
        let http = &live.http;
        let resp = retry(|| {
            let req = http.guild_members(g).limit(limit);
            match after {
                Some(a) => req.after(a),
                None => req,
            }
        })
        .await?;
        let list = resp.models().await?;
        Ok(list.into_iter().map(HostMember::from).collect())
    }

    /// One member of the guild, with the roles they have. Unlike `members`, this needs no privileged intent.
    pub async fn member(&self, guild: &str, user: &str) -> anyhow::Result<HostMember> {
        let live = self.live()?;
        let (g, u): (Id<GuildMarker>, Id<UserMarker>) = (snowflake(guild)?, snowflake(user)?);
        let m = retry(|| live.http.guild_member(g, u))
            .await?
            .model()
            .await?;
        Ok(m.into())
    }

    /// Up to `limit` (1 to 100) messages of the channel, newest first, those before the message `before` if given.
    pub async fn messages(
        &self,
        channel: &str,
        limit: u16,
        before: Option<&str>,
    ) -> anyhow::Result<Vec<HostMessage>> {
        let live = self.live()?;
        let ch: Id<ChannelMarker> = snowflake(channel)?;
        let limit = limit.clamp(1, 100);
        let http = &live.http;
        let list = match before.map(snowflake::<MessageMarker>).transpose()? {
            Some(b) => {
                retry(|| http.channel_messages(ch).before(b).limit(limit))
                    .await?
                    .models()
                    .await?
            }
            None => {
                retry(|| http.channel_messages(ch).limit(limit))
                    .await?
                    .models()
                    .await?
            }
        };
        Ok(list
            .into_iter()
            .map(|m| HostMessage {
                id: m.id.to_string(),
                author_id: m.author.id.to_string(),
                author_name: (m.member.as_ref().and_then(|m| m.nick.clone()))
                    .or_else(|| m.author.global_name.clone())
                    .unwrap_or_else(|| m.author.name.clone()),
                author_is_bot: m.author.bot,
                content: m.content,
                timestamp_ms: m.timestamp.as_micros() / 1000,
            })
            .collect())
    }

    /// Sends `text` to the channel in as many messages as 2,000 characters each take; nobody is pinged. Returns the
    /// id of the last message.
    pub async fn send(&self, channel: &str, text: &str) -> anyhow::Result<String> {
        let live = self.live()?;
        let ch: Id<ChannelMarker> = snowflake(channel)?;
        let none = AllowedMentions::default();
        let mut last = None;
        for part in split::split(text, split::LIMIT) {
            let m = retry(|| {
                (live.http.create_message(ch))
                    .allowed_mentions(Some(&none))
                    .content(&part)
            })
            .await?
            .model()
            .await?;
            last = Some(m.id.to_string());
        }
        last.ok_or_else(|| anyhow::anyhow!("nothing to send"))
    }

    /// All the guilds the bot is in.
    pub async fn guilds(&self) -> anyhow::Result<Vec<HostGuild>> {
        let live = self.live()?;
        let http = &live.http;
        let mut all = Vec::new();
        loop {
            let after = all
                .last()
                .map(|g: &HostGuild| snowflake(&g.id))
                .transpose()?;
            let page = retry(|| {
                let req = http.current_user_guilds().limit(200);
                match after {
                    Some(a) => req.after(a),
                    None => req,
                }
            })
            .await?
            .models()
            .await?;
            let full = page.len() == 200;
            all.extend(page.into_iter().map(|g| HostGuild {
                id: g.id.to_string(),
                name: g.name,
            }));
            if !full {
                return Ok(all);
            }
        }
    }

    /// The channels of the guild, categories and voice channels included.
    pub async fn channels(&self, guild: &str) -> anyhow::Result<Vec<HostChannel>> {
        let live = self.live()?;
        let g: Id<GuildMarker> = snowflake(guild)?;
        let list = retry(|| live.http.guild_channels(g))
            .await?
            .models()
            .await?;
        Ok(list
            .into_iter()
            .map(|c| HostChannel {
                id: c.id.to_string(),
                name: c.name.unwrap_or_default(),
                text: matches!(
                    c.kind,
                    ChannelType::GuildText | ChannelType::GuildAnnouncement
                ),
                position: c.position.unwrap_or_default(),
                parent_id: c.parent_id.map(|p| p.to_string()),
            })
            .collect())
    }

    /// Sends one message with a row of buttons (`text` at most 2,000 characters). Returns its id.
    pub async fn send_buttons(
        &self,
        channel: &str,
        text: &str,
        buttons: &[Button],
    ) -> anyhow::Result<String> {
        self.send_components(channel, text, &buttons_row(buttons))
            .await
    }

    /// Sends one message with rows of buttons and select menus (`text` at most 2,000 characters). Returns its id.
    pub async fn send_components(
        &self,
        channel: &str,
        text: &str,
        rows: &[ComponentRow],
    ) -> anyhow::Result<String> {
        let live = self.live()?;
        let ch: Id<ChannelMarker> = snowflake(channel)?;
        let rows = self::rows(rows)?;
        let none = AllowedMentions::default();
        let m = retry(|| {
            (live.http.create_message(ch))
                .allowed_mentions(Some(&none))
                .content(text)
                .components(&rows)
        })
        .await?
        .model()
        .await?;
        Ok(m.id.to_string())
    }

    /// Edits a message of the bot: `text` None keeps the text; `buttons` None keeps the buttons, `Some(&[])` takes
    /// them away (as does a press's `ButtonReply::Update`).
    pub async fn edit(
        &self,
        channel: &str,
        message: &str,
        text: Option<&str>,
        buttons: Option<&[Button]>,
    ) -> anyhow::Result<()> {
        let rows = buttons.map(buttons_row);
        self.edit_components(channel, message, text, rows.as_deref())
            .await
    }

    /// Edits a message of the bot as `edit` does, with rows of buttons and select menus.
    pub async fn edit_components(
        &self,
        channel: &str,
        message: &str,
        text: Option<&str>,
        rows: Option<&[ComponentRow]>,
    ) -> anyhow::Result<()> {
        let live = self.live()?;
        let (ch, msg): (Id<ChannelMarker>, Id<MessageMarker>) =
            (snowflake(channel)?, snowflake(message)?);
        let rows = rows.map(self::rows).transpose()?;
        let none = AllowedMentions::default();
        retry(|| {
            let mut req = (live.http.update_message(ch, msg)).allowed_mentions(Some(&none));
            if let Some(t) = text {
                req = req.content(Some(t));
            }
            if let Some(r) = &rows {
                req = req.components(Some(r));
            }
            req
        })
        .await?;
        Ok(())
    }
}

/// A press of a button or a choice in a select menu the host sent, after the same check as a command's (`allowed`).
pub struct ButtonPress {
    pub core: Arc<Core>,
    pub bot_id: i64,
    pub rest: Rest,
    pub user_id: String,
    pub channel_id: String,
    pub guild_id: Option<String>,
    /// The message the button is on, and its text.
    pub message_id: String,
    pub message_text: String,
    pub custom_id: String,
    pub values: Vec<String>,
}

/// What a press answers (Discord waits three seconds for it: do slow work after `Ignore`, through `rest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ButtonReply {
    /// Acknowledge, change nothing.
    Ignore,
    /// Rewrite the message the button is on: `text` None keeps the text, `buttons` None keeps the buttons and
    /// `Some(vec![])` takes them away.
    Update {
        text: Option<String>,
        buttons: Option<Vec<Button>>,
    },
    /// `Update` with rows of buttons and select menus.
    UpdateRows {
        text: Option<String>,
        rows: Option<Vec<ComponentRow>>,
    },
    /// A note only the presser sees.
    Private(String),
}

pub type ButtonHandler =
    Arc<dyn Fn(ButtonPress) -> BoxFuture<'static, anyhow::Result<ButtonReply>> + Send + Sync>;

#[derive(Default)]
pub(crate) struct Handlers(Mutex<Vec<(String, ButtonHandler)>>);

/// Adds (or replaces) the handler of the buttons whose `custom_id` starts with `prefix` and then `:` (or is
/// `prefix`). Buttons outlive the process, so add it at start, before the session.
pub fn add_button_handler(core: &Core, prefix: &str, handler: ButtonHandler) {
    let h = core.state::<Handlers>();
    let mut all = h.0.lock().unwrap();
    all.retain(|(p, _)| p != prefix);
    all.push((prefix.to_string(), handler));
}

pub(crate) fn handler_of(core: &Core, custom_id: &str) -> Option<ButtonHandler> {
    let prefix = custom_id.split(':').next().unwrap_or(custom_id);
    let h = core.state::<Handlers>();
    let all = h.0.lock().unwrap();
    all.iter()
        .find(|(p, _)| p == prefix)
        .map(|(_, h)| h.clone())
}
