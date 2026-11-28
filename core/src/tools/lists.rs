//! Tool lists (design-crate-split 5.4): a scope may hold the names of the tools it allows (`tool_lists`). A turn's
//! tools are those every scope it sees for its tools (`scopes::visible(.., Use::Tools)`) allows: the lists meet, and
//! a scope without one takes nothing away; an empty one allows nothing. Lists of one `group` (a speaker's roles)
//! are joined first, then meet the others.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use crate::Core;
use crate::scopes::{self, ScopeRef, Use};
use crate::thread::Conversation;
use crate::tools::Turn;

/// The tool names a turn may have; None: no limit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowed(pub Option<BTreeSet<String>>);

impl Allowed {
    pub fn permits(&self, name: &str) -> bool {
        self.0.as_ref().is_none_or(|a| a.contains(name))
    }

    /// Takes away what `list` does not name (None: nothing).
    fn meet(&mut self, list: Option<BTreeSet<String>>) {
        let Some(list) = list else { return };
        self.0 = Some(match self.0.take() {
            Some(a) => a.intersection(&list).cloned().collect(),
            None => list,
        });
    }
}

/// The scope's list; None: it has none.
pub fn get(core: &Core, scope: ScopeRef) -> anyhow::Result<Option<Vec<String>>> {
    let json: Option<String> = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT tools FROM tool_lists WHERE scope_kind = ?1 AND scope_id = ?2",
            params![scope.kind, scope.id],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
}

/// Writes the scope's list (None: no limit). The tools are part of the prompt cache key, so every conversation whose
/// tool definitions see the scope starts a new epoch, which renders its prefix again too (design-thread-unification
/// 3.4.3); the history stays. A speaker's or a role's list is not in the definitions (5.4.3) and starts none.
pub fn set(core: &Core, scope: ScopeRef, names: Option<&[String]>) -> anyhow::Result<()> {
    let want = names.map(list_json).transpose()?;
    let now = get(core, scope)?.map(|t| list_json(&t)).transpose()?;
    if want == now {
        return Ok(());
    }
    core.db.with(|c| {
        match &want {
            Some(list) => c.execute(
                "INSERT INTO tool_lists(scope_kind, scope_id, tools) VALUES (?1, ?2, ?3)
                 ON CONFLICT(scope_kind, scope_id) DO UPDATE SET tools = excluded.tools",
                params![scope.kind, scope.id, list],
            )?,
            None => c.execute(
                "DELETE FROM tool_lists WHERE scope_kind = ?1 AND scope_id = ?2",
                params![scope.kind, scope.id],
            )?,
        };
        Ok(())
    })?;
    let Some(kind) = core.scopes.get(scope.kind) else {
        return Ok(());
    };
    for conv in crate::thread::all_conversations(core)? {
        let seen = kind.visible(core, &turn_of(&conv), Use::Tools)?;
        if seen.iter().any(|v| v.id == scope.id) {
            crate::thread::bump_epoch(core, conv.thread_id)?;
        }
    }
    Ok(())
}

/// What `turn` may have: the lists of the scopes it sees for its tools, met (5.4.1).
pub fn allowed(core: &Core, turn: &Turn<'_>) -> anyhow::Result<Allowed> {
    Ok(narrowing(core, turn)?.0)
}

/// `allowed`, and the scopes with a list that it met (for `/tool`), in section order.
pub fn narrowing(
    core: &Core,
    turn: &Turn<'_>,
) -> anyhow::Result<(Allowed, Vec<(ScopeRef, Vec<String>)>)> {
    let mut out = Allowed::default();
    let mut by = Vec::new();
    // A group's lists joined; None once one of them has no list.
    let mut groups: Vec<(i64, Option<BTreeSet<String>>)> = Vec::new();
    for (scope, v) in scopes::visible(core, turn, Use::Tools)? {
        let list = get(core, scope)?;
        if let Some(l) = &list {
            by.push((scope, l.clone()));
        }
        let list = list.map(|l| l.into_iter().collect::<BTreeSet<_>>());
        match v.group {
            None => out.meet(list),
            Some(g) => match groups.iter_mut().find(|(id, _)| *id == g) {
                Some((_, joined)) => {
                    *joined = joined.take().zip(list).map(|(mut a, b)| {
                        a.extend(b);
                        a
                    });
                }
                None => groups.push((g, list)),
            },
        }
    }
    for (_, joined) in groups {
        out.meet(joined);
    }
    Ok((out, by))
}

/// The turn of a conversation without speakers: the one its tool definitions are made for (5.4.3).
pub fn turn_of(conv: &Conversation) -> Turn<'_> {
    Turn {
        thread_id: conv.thread_id,
        bot_id: conv.bot_id,
        channel: conv.channel.as_ref(),
        speakers: &[],
    }
}

/// The names sorted and once each, as JSON.
pub(crate) fn list_json(names: &[String]) -> anyhow::Result<String> {
    let mut names = names.to_vec();
    names.sort();
    names.dedup();
    Ok(serde_json::to_string(&names)?)
}
