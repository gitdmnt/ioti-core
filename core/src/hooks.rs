//! OWNER: Core. What a host puts into the core's turns (design-crate-split 5.6.1 and 5.8): the turn's setup
//! (`Setup`) and the hooks around a turn (`TurnHooks`). Each is set once (`Core::set_setup`, `Core::set_hooks`). What a
//! turn tells the host afterwards goes out as events instead (`CoreEvent::TurnEnded`, `ThreadStatus`, `RoutineEnded`,
//! `LimitWait`).

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::{Message, Model, StopReason};
use tokio_util::sync::CancellationToken;

use crate::tools::Turn;
use crate::{Core, roles, skills};

/// What a conversation's turn runs with.
#[derive(Clone, Debug)]
pub struct TurnSetup {
    /// "You are {name}" in the prefix.
    pub name: String,
    /// ", {title}" after the name; empty: none.
    pub title: String,
    /// Ends the `system` section of the prefix, after the name and, in a thread with a channel, the core's text about
    /// the channel.
    pub role_prompt: String,
    /// provider/id
    pub model: String,
    /// Reasoning effort of the turns; None = no reasoning request.
    pub effort: Option<ioti_router::Effort>,
    /// The bot's model roles, for the background calls around the turns.
    pub roles: roles::Roles,
    /// SOUL.md.
    pub soul: PathBuf,
    /// The working directory of the turn's tools; made when missing.
    pub cwd: PathBuf,
    /// Tools the host takes from the conversation after the tool lists (the ioti app's bot settings).
    pub without: Vec<String>,
    /// Directories besides `cwd` where the turn's `write` and `edit` may write (the ioti app: the registered
    /// projects); read again every turn. Empty: `cwd` only, as for every run that does not come through here.
    pub writable: Vec<PathBuf>,
}

pub trait Setup: Send + Sync {
    /// What the turns of the conversation on `thread_id` run with.
    fn turn(&self, core: &Core, thread_id: i64) -> anyhow::Result<TurnSetup>;
    /// The threads the host runs turns in through core (its conversations), those that share their own memory
    /// (`memory::own_scope`) in the order the first of them is the one its idle work goes to (the ioti app: each
    /// bot's default conversation, then those with a channel). `turns::start` resumes them and the idle check
    /// looks at them.
    fn conversations(&self, core: &Core) -> anyhow::Result<Vec<i64>>;
    /// The thread of the main conversation of connection `connection` of the entrances (`platform::Platform`'s
    /// `bot_id`; the ioti app: the bot's default conversation).
    fn main_thread(&self, core: &Core, connection: i64) -> anyhow::Result<i64>;
    /// The thread of the conversation with `channel` on connection `connection`, bound to that connection
    /// (`thread::ensure_channel` with the tool list `initial` when new; the ioti app: a conversation of the bot). Its
    /// turns run with `turn` and its replies go out through the connection (`connection`). By default the host
    /// runs no conversation with a channel, and a message for one is dropped.
    fn channel_thread(
        &self,
        _core: &Core,
        _connection: i64,
        _channel: &crate::thread::Channel,
        _initial: &[String],
    ) -> anyhow::Result<i64> {
        anyhow::bail!("this host runs no conversation with a channel")
    }
    /// The connection of the conversation with a channel on `thread_id` (the one `channel_thread` bound it to).
    fn connection(&self, _core: &Core, _thread_id: i64) -> Option<i64> {
        None
    }
}

/// A conversation's turn as it ended, for `TurnHooks::after_turn`.
pub struct AfterTurn<'a> {
    /// The live history, with the turn at `turn_start..`.
    pub messages: &'a [Message],
    pub turn_start: usize,
    pub stop: StopReason,
    /// A message from someone (not only system inputs) started the turn.
    pub by_user: bool,
    /// The turn's model.
    pub model: &'a Model,
    /// The turn's: a hook that asks a model stops when it fires.
    pub cancel: &'a CancellationToken,
}

/// Every method does nothing by default.
pub trait TurnHooks: Send + Sync {
    /// Before the inputs of a conversation's turn are stored: a note to add to the turn's system inputs. `origins` are
    /// those of the turn's messages from someone (`human`, `discord`), in order.
    fn before_turn(
        &self,
        _core: &Arc<Core>,
        _turn: &Turn<'_>,
        _origins: &[&str],
    ) -> Option<String> {
        None
    }

    /// After the model ended the turn: Some(text) appends `text` as a system input and runs the model once more.
    fn after_turn<'a>(
        &'a self,
        _core: &'a Arc<Core>,
        _turn: &'a Turn<'a>,
        _ended: &'a AfterTurn<'a>,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// Between the turns of a conversation that has been idle for a while (`consolidate::IDLE_MS`), checked every few
    /// minutes, holding the conversation's memory work (no turn and no memory pass of its bot runs meanwhile).
    fn between_turns<'a>(&'a self, _core: &'a Arc<Core>, _thread_id: i64) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// The turn of the conversation on `thread_id` ended (`result`: its answer and how it stopped; None: it failed
    /// before the model answered) with `messages`, before `CoreEvent::TurnEnded` goes out: the host sends the
    /// answer where it has to go (the ioti app: Discord, for a bot's default conversation).
    fn turn_ended(
        &self,
        _core: &Arc<Core>,
        _thread_id: i64,
        _result: Option<(&str, StopReason)>,
        _messages: &[Message],
    ) {
    }

    /// What happened lately, since `since` (ms), that the check of the memories' conditions of the conversation on
    /// `thread_id` (`invalidate.rs`) weighs besides the turn: sections of its prompt, each from a `#` heading after a
    /// blank line. Empty: nothing.
    fn recent_events(&self, _core: &Core, _thread_id: i64, _since: i64) -> String {
        String::new()
    }

    /// A skill was renamed from `old`; called in the rename, so nothing reads the old name after it.
    fn skill_renamed(&self, _core: &Core, _skill: &skills::Skill, _old: &str) {}
}

/// The hooks of a Core no host gave any.
pub(crate) struct NoHooks;

impl TurnHooks for NoHooks {}
