//! OWNER: CoreBots. What a host puts into the core's turns (design-crate-split 5.6.1 and 5.8): the turn's setup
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
}

pub trait Setup: Send + Sync {
    /// What the turns of the conversation on `thread_id` run with.
    fn turn(&self, core: &Core, thread_id: i64) -> anyhow::Result<TurnSetup>;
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
