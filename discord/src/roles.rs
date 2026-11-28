//! OWNER: Discord. The scope kind of a Discord role (`discord_role`, design-crate-split 5.7.4): what is kept about
//! a role, and its tool list, which the roles of the turn's speakers see. A speaker's roles are the ones their last
//! message carried (`seen`), kept in memory only: they change from message to message.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use twilight_model::channel::Message as DMessage;

use ioti_core::Core;
use ioti_core::scopes::{ScopeKind, ScopeRef, Section, Use, Visible};
use ioti_core::tools::Turn;

pub const KIND: &str = "discord_role";

/// By Core address and speaker: the roles of their last message.
type Held = HashMap<(usize, i64), Vec<i64>>;

static ROLES: LazyLock<Mutex<Held>> = LazyLock::new(Mutex::default);

fn key(core: &Core, speaker: i64) -> (usize, i64) {
    (core as *const Core as usize, speaker)
}

/// The roles the author of `m` holds in its server, `@everyone` (the server's id) included; none in a DM. An id
/// past i64 (after 2084) is no scope: it is logged and left out (5.7.5).
pub(crate) fn of(m: &DMessage) -> Vec<i64> {
    let Some(guild) = m.guild_id else {
        return Vec::new();
    };
    let held = m
        .member
        .as_ref()
        .map(|p| p.roles.as_slice())
        .unwrap_or_default();
    (held.iter().map(|r| r.get()))
        .chain([guild.get()])
        .filter_map(|id| {
            let id = i64::try_from(id);
            if id.is_err() {
                tracing::warn!("discord role id past i64: left out");
            }
            id.ok()
        })
        .collect()
}

/// The roles `speaker` held in the message just taken.
pub(crate) fn seen(core: &Core, speaker: i64, roles: &[i64]) {
    ROLES
        .lock()
        .unwrap()
        .insert(key(core, speaker), roles.to_vec());
}

/// The role was deleted in its server (`GUILD_ROLE_DELETE`): what is kept about it goes.
pub(crate) fn deleted(core: &Core, role: u64) {
    let Ok(id) = i64::try_from(role) else { return };
    if let Err(e) = ioti_core::scopes::forget(core, ScopeRef::new(KIND, id)) {
        tracing::warn!("discord role {id}: {e:#}");
    }
}

pub struct RoleScope;

impl ScopeKind for RoleScope {
    fn name(&self) -> &'static str {
        KIND
    }

    /// The roles of the turn's speakers. For the tools each speaker's roles are a group of their own, so a speaker's
    /// roles join and the speakers then meet (5.4.2); none for the tool definitions. No skills yet.
    fn visible(&self, core: &Core, turn: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>> {
        if use_ == Use::Skills {
            return Ok(Vec::new());
        }
        let roles = ROLES.lock().unwrap();
        let mut out: Vec<Visible> = Vec::new();
        for &speaker in turn.speakers {
            for &id in roles.get(&key(core, speaker)).into_iter().flatten() {
                match use_ {
                    Use::Tools => out.push(Visible {
                        id,
                        label: id.to_string(),
                        group: Some(speaker),
                    }),
                    _ if out.iter().any(|v| v.id == id) => {}
                    _ => out.push(Visible::new(id, id.to_string())),
                }
            }
        }
        Ok(out)
    }

    fn section(&self) -> Section {
        Section {
            order: 45,
            heading: "what you keep about a Discord role, for whoever holds it",
            prefix: false,
        }
    }
}
