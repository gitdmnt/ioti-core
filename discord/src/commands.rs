//! OWNER: Discord. Discord's own slash commands (application commands, design-platform-abstraction 4.6): `/tool`,
//! `/compact` and `/memory sync` of core's built-in commands, and the commands the host adds (`add_command`). They
//! are sent to Discord when a session starts (`register_commands`: all of them, overwriting what was there) and
//! arrive as interactions (`interaction`): the person is checked as a message's author is (`allowed`), the command
//! runs in the conversation of the channel it came from and its answer is the interaction's. A command answers as a
//! deferred response (it may take longer than the three seconds Discord waits); a refusal answers at once and only
//! to the person (ephemeral).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use twilight_http::Client;
use twilight_model::application::command::CommandOptionValue as CommandOptionValueDef;
use twilight_model::application::command::{
    Command, CommandOption, CommandOptionChoice, CommandOptionChoiceValue, CommandOptionType,
    CommandType,
};
use twilight_model::application::interaction::application_command::{
    CommandDataOption, CommandOptionValue,
};
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::channel::message::MessageFlags;
use twilight_model::channel::message::component::Component;
use twilight_model::http::interaction::{
    InteractionResponse, InteractionResponseData, InteractionResponseType,
};
use twilight_model::id::marker::ApplicationMarker;

use ioti_core::platform::{ChannelRef, command_cx, run_command};
use ioti_core::slash::{Builtin, CommandCx};

use super::*;

/// A command the host adds: its name, description and options (strings, optionally with a fixed list of choices),
/// and what answers an interaction. It is called after the same check as the built-in commands' (`allowed`).
#[derive(Clone)]
pub struct HostCommand {
    /// Lowercase, as Discord wants it; not one of the built-in commands' (`tool`, `compact`, `memory`).
    pub name: String,
    pub description: String,
    pub options: Vec<HostOption>,
    pub run: Arc<dyn Fn(HostCall) -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>,
}

/// What a host command's option takes. Whatever it is, the value reaches `HostCall::options` as text: a user's or
/// a channel's id, an integer in decimal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptionKind {
    #[default]
    String,
    /// Discord's user picker.
    User,
    /// Discord's channel picker.
    Channel,
    Integer,
}

/// An option of a host command (text unless `kind` says otherwise).
#[derive(Clone, Debug, Default)]
pub struct HostOption {
    pub name: String,
    pub description: String,
    pub required: bool,
    /// (label shown, value passed); empty: any text.
    pub choices: Vec<(String, String)>,
    pub kind: OptionKind,
    /// The range of an `Integer` option.
    pub min: Option<i64>,
    pub max: Option<i64>,
}

/// What a host command is called with.
pub struct HostCall {
    pub core: Arc<Core>,
    pub bot_id: i64,
    /// The conversation it runs in: the channel's (a DM's is its user's own), or the bot's main one in the DM of
    /// an owner of a bot without a role.
    pub thread_id: i64,
    pub user_id: String,
    pub channel_id: String,
    /// None in a DM.
    pub guild_id: Option<String>,
    /// The options the person gave, by name.
    pub options: HashMap<String, String>,
    /// Discord, for what the command does besides answering (roles, past messages, other channels, buttons).
    pub rest: Rest,
    reply_rows: Arc<Mutex<Vec<Component>>>,
}

impl HostCall {
    /// A call from its fields, with no rows set.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        core: Arc<Core>,
        bot_id: i64,
        thread_id: i64,
        user_id: String,
        channel_id: String,
        guild_id: Option<String>,
        options: HashMap<String, String>,
        rest: Rest,
    ) -> Self {
        HostCall {
            core,
            bot_id,
            thread_id,
            user_id,
            channel_id,
            guild_id,
            options,
            rest,
            reply_rows: Arc::default(),
        }
    }

    /// An `Integer` option the person gave.
    pub fn integer(&self, name: &str) -> Option<i64> {
        self.options.get(name)?.parse().ok()
    }

    /// Puts rows of buttons and select menus under the command's answer.
    pub fn set_components(&self, rows: &[ComponentRow]) -> anyhow::Result<()> {
        *self.reply_rows.lock().unwrap() = rest::rows(rows)?;
        Ok(())
    }
}

#[derive(Default)]
struct Added(Mutex<Vec<HostCommand>>);

/// Adds (or replaces, by name) a command of the host. It is sent to Discord at the next session start, so add it
/// before `start`.
pub fn add_command(core: &Core, cmd: HostCommand) -> anyhow::Result<()> {
    anyhow::ensure!(
        !["tool", "compact", "memory"].contains(&cmd.name.as_str()),
        "`{}` is a built-in command",
        cmd.name
    );
    let added = core.state::<Added>();
    let mut all = added.0.lock().unwrap();
    all.retain(|c| c.name != cmd.name);
    all.push(cmd);
    Ok(())
}

fn added(core: &Core) -> Vec<HostCommand> {
    core.state::<Added>().0.lock().unwrap().clone()
}

fn option(
    kind: CommandOptionType,
    name: &str,
    description: &str,
    required: bool,
    choices: Vec<(String, String)>,
) -> CommandOption {
    CommandOption {
        autocomplete: None,
        channel_types: None,
        choices: (!choices.is_empty()).then(|| {
            (choices.into_iter())
                .map(|(name, value)| CommandOptionChoice {
                    name,
                    name_localizations: None,
                    value: CommandOptionChoiceValue::String(value),
                })
                .collect()
        }),
        description: description.into(),
        description_localizations: None,
        kind,
        max_length: None,
        max_value: None,
        min_length: None,
        min_value: None,
        name: name.into(),
        name_localizations: None,
        options: None,
        file_types: None,
        required: (kind != CommandOptionType::SubCommand).then_some(required),
    }
}

#[allow(deprecated)]
fn command(name: &str, description: &str, options: Vec<CommandOption>) -> Command {
    Command {
        application_id: None,
        contexts: None,
        default_member_permissions: None,
        description: description.into(),
        description_localizations: None,
        dm_permission: None,
        guild_id: None,
        id: None,
        integration_types: None,
        kind: CommandType::ChatInput,
        name: name.into(),
        name_localizations: None,
        nsfw: None,
        options,
        version: Id::new(1),
    }
}

/// What Discord is told: the built-in commands, then the host's.
pub(crate) fn definitions(core: &Core) -> Vec<Command> {
    let ja = i18n::lang(core) == Lang::Ja;
    let t = |ja_text: &'static str, en: &'static str| if ja { ja_text } else { en };
    let string = CommandOptionType::String;
    let mut all = vec![
        command(
            Builtin::Tool.name(),
            t(
                "このチャンネルの会話のツールを表示、変更する",
                "Show or change the tools of this conversation",
            ),
            vec![option(
                string,
                "args",
                t(
                    "[<scope_kind> [<scope_id>]] [add|remove <name>… | reset]",
                    "[<scope_kind> [<scope_id>]] [add|remove <name>… | reset]",
                ),
                false,
                Vec::new(),
            )],
        ),
        command(
            Builtin::Compact.name(),
            t("この会話をいま圧縮する", "Compact this conversation now"),
            vec![option(
                string,
                "focus",
                t("要約で残したいこと", "What the summary should keep"),
                false,
                Vec::new(),
            )],
        ),
    ];
    let (memory, sync) = Builtin::MemorySync.name().split_once(' ').unwrap();
    all.push(command(
        memory,
        t("記憶", "Memory"),
        vec![option(
            CommandOptionType::SubCommand,
            sync,
            t("記憶をいま整理する", "Consolidate the memory now"),
            false,
            Vec::new(),
        )],
    ));
    for c in added(core) {
        let options = (c.options.iter())
            .map(|o| {
                let kind = match o.kind {
                    OptionKind::String => string,
                    OptionKind::User => CommandOptionType::User,
                    OptionKind::Channel => CommandOptionType::Channel,
                    OptionKind::Integer => CommandOptionType::Integer,
                };
                let mut d = option(kind, &o.name, &o.description, o.required, o.choices.clone());
                if o.kind == OptionKind::Integer {
                    d.choices = None;
                    d.min_value = o.min.map(CommandOptionValueDef::Integer);
                    d.max_value = o.max.map(CommandOptionValueDef::Integer);
                }
                d
            })
            .collect();
        all.push(command(&c.name, &c.description, options));
    }
    all
}

/// Sends the commands to Discord for the application, replacing what it had.
pub(crate) async fn register_commands(core: &Core, live: &Live, app: Id<ApplicationMarker>) {
    let defs = definitions(core);
    let sent = async {
        live.http
            .interaction(app)
            .set_global_commands(&defs)
            .await?;
        anyhow::Ok(())
    };
    if let Err(e) = sent.await {
        tracing::warn!("discord bot {} commands: {e:#}", live.bot_id);
    }
}

/// The roles the person holds in the server of the interaction, `@everyone` (the server's id) included; None in a DM.
pub(crate) fn member_roles(i: &Interaction) -> Option<Vec<i64>> {
    let (member, guild) = (i.member.as_ref()?, i.guild_id?);
    Some(
        (member.roles.iter().map(|r| r.get()))
            .chain([guild.get()])
            .filter_map(|id| i64::try_from(id).ok())
            .collect(),
    )
}

/// The same condition as a message's (`route`): not blocked, and the role's holder when the bot has one, else an
/// owner. `roles`: those of the person (`member_roles`; a DM's are looked up, `dm_roles`).
fn allowed(cfg: &BotConfig, user: &str, roles: &[i64]) -> bool {
    if cfg.blocked_users.iter().any(|u| u.trim() == user) {
        return false;
    }
    match cfg.role_id() {
        Some(role) => roles.contains(&role),
        None => cfg.owners.iter().any(|u| u.trim() == user),
    }
}

/// What an interaction asks for.
pub(crate) enum What {
    Builtin(Builtin, String),
    Host(HostCommand, HashMap<String, String>),
}

pub(crate) struct Run {
    pub(crate) what: What,
    user_id: String,
    pub(crate) channel: ChannelRef,
    /// The owner of a bot without a role, in a DM: the bot's main conversation.
    pub(crate) main: bool,
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum Plan {
    /// Not for this person: answered to them alone.
    Refuse,
    /// Not a command the bot has (Discord may still list an old one).
    Unknown,
    Run(Run),
}

fn strings(options: &[CommandDataOption]) -> HashMap<String, String> {
    (options.iter())
        .filter_map(|o| match &o.value {
            CommandOptionValue::String(s) => Some((o.name.clone(), s.clone())),
            CommandOptionValue::Integer(n) => Some((o.name.clone(), n.to_string())),
            CommandOptionValue::User(id) => Some((o.name.clone(), id.to_string())),
            CommandOptionValue::Channel(id) => Some((o.name.clone(), id.to_string())),
            _ => None,
        })
        .collect()
}

/// The conversation's channel: a server's carries its name and a thread's parent, as a message's.
fn channel_of_interaction(bot_id: i64, i: &Interaction) -> Option<ChannelRef> {
    let c = i.channel.as_ref()?;
    let id = c.id;
    let name = c.name.as_deref().filter(|_| i.guild_id.is_some());
    let parent = c.parent_id.filter(|_| c.kind.is_thread());
    Some(ChannelRef {
        group: i.guild_id.map(|g| g.to_string()),
        id: id.to_string(),
        address: address(bot_id, id.get()),
        parent: parent.map(|p| p.to_string()),
        name: name.map(|n| format!("#{n}")).unwrap_or_default(),
    })
}

/// Decides what an application command interaction does. `roles`: the person's (`member_roles`, or the DM's
/// `dm_roles`).
pub(crate) fn plan(
    core: &Core,
    cfg: &BotConfig,
    bot_id: i64,
    i: &Interaction,
    roles: &[i64],
) -> Plan {
    let (Some(user), Some(InteractionData::ApplicationCommand(data))) = (i.author_id(), &i.data)
    else {
        return Plan::Unknown;
    };
    let user = user.to_string();
    if !allowed(cfg, &user, roles) {
        return Plan::Refuse;
    }
    let what = match data.name.as_str() {
        "tool" => What::Builtin(
            Builtin::Tool,
            strings(&data.options).remove("args").unwrap_or_default(),
        ),
        "compact" => What::Builtin(
            Builtin::Compact,
            strings(&data.options).remove("focus").unwrap_or_default(),
        ),
        "memory" if data.options.iter().any(|o| o.name == "sync") => {
            What::Builtin(Builtin::MemorySync, String::new())
        }
        name => match added(core).into_iter().find(|c| c.name == name) {
            Some(c) => What::Host(c, strings(&data.options)),
            None => return Plan::Unknown,
        },
    };
    let Some(channel) = channel_of_interaction(bot_id, i) else {
        return Plan::Unknown;
    };
    Plan::Run(Run {
        what,
        user_id: user,
        main: cfg.role_id().is_none() && i.guild_id.is_none(),
        channel,
    })
}

/// Runs it and returns the answer text with the rows to put under it.
pub(crate) async fn execute(core: &Arc<Core>, bot_id: i64, run: Run) -> (String, Vec<Component>) {
    let cx = command_cx(core, bot_id, NAME, (!run.main).then_some(&run.channel));
    let cx: CommandCx = match cx {
        Ok(cx) => cx,
        Err(e) => return (format!("{e:#}"), Vec::new()),
    };
    match run.what {
        What::Builtin(b, args) => (run_command(core, &cx, b, &args).await, Vec::new()),
        What::Host(c, options) => {
            let call = HostCall::new(
                core.clone(),
                bot_id,
                cx.thread_id,
                run.user_id,
                run.channel.id,
                run.channel.group,
                options,
                rest(core, bot_id),
            );
            let rows = call.reply_rows.clone();
            match (c.run)(call).await {
                Ok(text) => (text, std::mem::take(&mut rows.lock().unwrap())),
                Err(e) => (format!("/{}: {e:#}", c.name), Vec::new()),
            }
        }
    }
}

fn refusal(lang: Lang, plan: &Plan) -> &'static str {
    match (plan, lang) {
        (Plan::Refuse, Lang::Ja) => "このコマンドを使う権限がありません。",
        (Plan::Refuse, Lang::En) => "You are not allowed to use this command.",
        (_, Lang::Ja) => "このコマンドは使えません。",
        (_, Lang::En) => "This command is not available.",
    }
}

fn reply(
    kind: InteractionResponseType,
    content: Option<String>,
    ephemeral: bool,
) -> InteractionResponse {
    InteractionResponse {
        kind,
        data: Some(InteractionResponseData {
            allowed_mentions: Some(AllowedMentions::default()),
            content,
            flags: ephemeral.then_some(MessageFlags::EPHEMERAL),
            ..Default::default()
        }),
    }
}

async fn roles_of(live: &Live, cfg: &BotConfig, i: &Interaction) -> Vec<i64> {
    match (member_roles(i), i.author_id()) {
        (Some(roles), _) => roles,
        (None, Some(user)) => dm_roles(live, user, cfg).await,
        (None, None) => Vec::new(),
    }
}

/// A press of a button: checked as a command's person is (`allowed`), then the handler added for its `custom_id`
/// answers by rewriting the message, a note to the presser, or nothing.
async fn press(core: Arc<Core>, live: Arc<Live>, i: Interaction) {
    let (Some(InteractionData::MessageComponent(data)), Some(user)) = (&i.data, i.author_id())
    else {
        return;
    };
    let cfg = config(&core, live.bot_id);
    let roles = roles_of(&live, &cfg, &i).await;
    let api = live.http.interaction(i.application_id);
    let lang = i18n::lang(&core);
    let private = |text: String| {
        reply(
            InteractionResponseType::ChannelMessageWithSource,
            Some(text),
            true,
        )
    };
    let handler = rest::handler_of(&core, &data.custom_id);
    let response = match (
        allowed(&cfg, &user.to_string(), &roles),
        handler,
        &i.channel,
    ) {
        (false, ..) => private(refusal(lang, &Plan::Refuse).into()),
        (true, None, _) | (true, _, None) => private(refusal(lang, &Plan::Unknown).into()),
        (true, Some(handler), Some(channel)) => {
            let press = ButtonPress {
                core: core.clone(),
                bot_id: live.bot_id,
                rest: rest(&core, live.bot_id),
                user_id: user.to_string(),
                channel_id: channel.id.to_string(),
                guild_id: i.guild_id.map(|g| g.to_string()),
                message_id: (i.message.as_ref()).map_or_else(String::new, |m| m.id.to_string()),
                message_text: (i.message.as_ref()).map_or_else(String::new, |m| m.content.clone()),
                custom_id: data.custom_id.clone(),
                values: data.values.clone(),
            };
            let update = |text, rows: Option<Vec<ComponentRow>>| {
                let components = match rows.as_deref().map(rest::rows).transpose() {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("discord bot {} components: {e:#}", live.bot_id);
                        None
                    }
                };
                InteractionResponse {
                    kind: InteractionResponseType::UpdateMessage,
                    data: Some(InteractionResponseData {
                        allowed_mentions: Some(AllowedMentions::default()),
                        content: text,
                        components,
                        ..Default::default()
                    }),
                }
            };
            match handler(press).await {
                Ok(ButtonReply::Ignore) => InteractionResponse {
                    kind: InteractionResponseType::DeferredUpdateMessage,
                    data: None,
                },
                Ok(ButtonReply::Private(text)) => private(text),
                Ok(ButtonReply::Update { text, buttons }) => {
                    update(text, buttons.as_deref().map(rest::buttons_row))
                }
                Ok(ButtonReply::UpdateRows { text, rows }) => update(text, rows),
                Err(e) => private(format!("{e:#}")),
            }
        }
    };
    if let Err(e) = api.create_response(i.id, &i.token, &response).await {
        tracing::warn!("discord bot {} button: {e:#}", live.bot_id);
    }
}

/// Answers one interaction of the gateway.
pub(crate) async fn interaction(core: Arc<Core>, live: Arc<Live>, i: Interaction) {
    match i.kind {
        InteractionType::ApplicationCommand => {}
        InteractionType::MessageComponent => return press(core, live, i).await,
        _ => return,
    }
    let cfg = config(&core, live.bot_id);
    let roles = roles_of(&live, &cfg, &i).await;
    let plan = plan(&core, &cfg, live.bot_id, &i, &roles);
    let http: &Client = &live.http;
    let api = http.interaction(i.application_id);
    let run = match plan {
        Plan::Run(run) => run,
        other => {
            let text = refusal(i18n::lang(&core), &other).to_string();
            let r = reply(
                InteractionResponseType::ChannelMessageWithSource,
                Some(text),
                true,
            );
            if let Err(e) = api.create_response(i.id, &i.token, &r).await {
                tracing::warn!("discord bot {} interaction: {e:#}", live.bot_id);
            }
            return;
        }
    };
    let r = reply(
        InteractionResponseType::DeferredChannelMessageWithSource,
        None,
        false,
    );
    if let Err(e) = api.create_response(i.id, &i.token, &r).await {
        tracing::warn!("discord bot {} interaction: {e:#}", live.bot_id);
        return;
    }
    let (text, rows) = execute(&core, live.bot_id, run).await;
    let parts = match split::split(&text, split::LIMIT) {
        p if p.is_empty() => vec!["-".to_string()],
        p => p,
    };
    let none = AllowedMentions::default();
    let last = parts.len() - 1;
    for (n, part) in parts.iter().enumerate() {
        let rows: &[Component] = if n == last { &rows } else { &[] };
        let sent = if n == 0 {
            (api.update_response(&i.token))
                .content(Some(part))
                .components(Some(rows))
                .allowed_mentions(Some(&none))
                .await
                .map(drop)
        } else {
            (api.create_followup(&i.token))
                .content(part)
                .components(rows)
                .allowed_mentions(Some(&none))
                .await
                .map(drop)
        };
        if let Err(e) = sent {
            tracing::warn!("discord bot {} interaction answer: {e:#}", live.bot_id);
            return;
        }
    }
}
