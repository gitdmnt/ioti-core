//! OWNER: Core. Scope kinds (design-crate-split 5.3): memories, skills and tool lists belong to a scope, a kind
//! (`scope_kind`, a name in code) and an id (`scope_id`, an integer referencing nothing). The kinds are registered in
//! code at start, core's (`all`, `thread`) by `register_base` and the host's after it; settings, rows, input and model
//! output never add one. A kind tells which of its ids a turn sees (`ScopeKind::visible`), where it goes among the
//! others, which skill directories it has and what goes when one of its scopes is gone (`forget`).

use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};

use crate::Core;
use crate::tools::Turn;

/// Everything, everywhere: id 0.
pub const ALL: &str = "all";
/// One thread: its id.
pub const THREAD: &str = "thread";
/// The ioti app's kinds that core still keys some things by (design-crate-split 7, S8): the skills' own
/// `skills::Scope`, the MCP servers, `image_generate` and `skill_manage` go by the turn's bot, and
/// `memory_ops.bot_id` keeps a bot. The app registers both kinds.
pub const BOT: &str = "bot";
pub const PROJECT: &str = "project";

/// A scope: a kind's name and one of its ids. Serialised `{"kind": "bot", "id": 3}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeRef {
    pub kind: &'static str,
    pub id: i64,
}

impl ScopeRef {
    pub const ALL: ScopeRef = ScopeRef { kind: ALL, id: 0 };

    pub const fn new(kind: &'static str, id: i64) -> Self {
        Self { kind, id }
    }

    /// A scope whose kind comes from a row or from outside: the name is kept for the process (`intern`).
    pub fn parse(kind: &str, id: i64) -> Self {
        Self {
            kind: intern(kind),
            id,
        }
    }

    /// `(m.scope_kind = 'bot' AND m.scope_id = 3)` for the table alias `alias`.
    pub fn sql(self, alias: &str) -> String {
        format!(
            "({alias}.scope_kind = '{}' AND {alias}.scope_id = {})",
            self.kind.replace('\'', "''"),
            self.id
        )
    }
}

impl Serialize for ScopeRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Out<'a> {
            kind: &'a str,
            id: i64,
        }
        Out {
            kind: self.kind,
            id: self.id,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for ScopeRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct In {
            kind: String,
            id: i64,
        }
        let i = In::deserialize(d)?;
        Ok(ScopeRef::parse(&i.kind, i.id))
    }
}

/// The kind names seen by this process. Registered kinds are here from the start; a name read from a row or from
/// the app is added once (a handful at most: rows only hold registered names).
static NAMES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

pub(crate) fn intern(kind: &str) -> &'static str {
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = names.iter().find(|n| **n == kind) {
        return n;
    }
    let n: &'static str = Box::leak(kind.to_owned().into_boxed_str());
    names.push(n);
    n
}

/// What the visible scopes are asked for: the same kind may show a turn other ids for each (5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    Memory,
    Skills,
    Tools,
}

/// One id a turn sees, with the name the prompt and tool answers give it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visible {
    pub id: i64,
    pub label: String,
    /// Lists of the same group are joined before they meet the others (5.4.1); None for most kinds.
    pub group: Option<i64>,
}

impl Visible {
    pub fn new(id: i64, label: impl Into<String>) -> Self {
        Self {
            id,
            label: label.into(),
            group: None,
        }
    }
}

/// Where a kind goes among the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    /// Smaller first.
    pub order: i32,
    /// What its memory is, in a few words (memory_add's `scope`).
    pub heading: &'static str,
    /// Its memory is in the prompt's memory section (pinned bodies, the index); the others are read with the tools.
    pub prefix: bool,
}

pub trait ScopeKind: Send + Sync {
    /// The kind's name: a constant of its code.
    fn name(&self) -> &'static str;
    /// The ids `turn` sees for `use_`.
    fn visible(&self, core: &Core, turn: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>>;
    fn section(&self) -> Section;
    /// After `forget` deleted the scope's rows of core's tables: what else goes.
    fn forget(&self, _core: &Core, _id: i64) -> anyhow::Result<()> {
        Ok(())
    }
    /// The skill directories of every scope of the kind, for discovery.
    fn skill_roots(&self, _core: &Core) -> anyhow::Result<Vec<crate::skills::Root>> {
        Ok(Vec::new())
    }
    /// Whether `memory_add` may write to `id` in `turn`: by default, one of the ids the turn sees for its memory.
    fn writable(&self, core: &Core, turn: &Turn<'_>, id: i64) -> anyhow::Result<bool> {
        Ok(self
            .visible(core, turn, Use::Memory)?
            .iter()
            .any(|v| v.id == id))
    }
    /// Whether `memory_add` offers the kind in `turn`: by default, when the turn sees one of its ids. A kind whose
    /// `writable` goes beyond what is seen says so here.
    fn offered(&self, core: &Core, turn: &Turn<'_>) -> anyhow::Result<bool> {
        Ok(!self.visible(core, turn, Use::Memory)?.is_empty())
    }

    /// The name the prompts give `id` beside its number (a person's display name); None for an id the kind does
    /// not know.
    fn label(&self, _core: &Core, _id: i64) -> Option<String> {
        None
    }
    /// Err when the kind has no scope `id` (a skill directory or an MCP server is about to be given to it); by
    /// default every id is one.
    fn check(&self, _core: &Core, _id: i64) -> anyhow::Result<()> {
        Ok(())
    }
    /// Whether the skill review may fix the repository skills of scope `id` through a managed copy of them
    /// (design-skills 7.7): the user's switch of the kind that has repository skills (the ioti app's projects).
    fn repo_autofix(&self, _core: &Core, _id: i64) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// The worktree the work on `thread_id` reads its repository skills from (design-skills 4.2), when it has one
    /// on disk: the kind that has repository skills answers (the ioti app's projects, for a task's thread).
    fn worktree(
        &self,
        _core: &Core,
        _thread_id: i64,
    ) -> anyhow::Result<Option<crate::skills::Tree>> {
        Ok(None)
    }
}

/// The registered kinds, in section order.
#[derive(Default)]
pub struct ScopeKinds(RwLock<Vec<Arc<dyn ScopeKind>>>);

impl ScopeKinds {
    /// Adds `kind`; a name registered already is an error.
    pub fn register(&self, kind: Arc<dyn ScopeKind>) -> anyhow::Result<()> {
        let mut kinds = self.0.write().unwrap_or_else(|e| e.into_inner());
        let name = kind.name();
        anyhow::ensure!(
            kinds.iter().all(|k| k.name() != name),
            "scope kind `{name}` is registered already"
        );
        {
            let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
            if !names.contains(&name) {
                names.push(name);
            }
        }
        kinds.push(kind);
        kinds.sort_by_key(|k| k.section().order);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn ScopeKind>> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|k| k.name() == name)
            .cloned()
    }

    /// Every kind, in section order.
    pub fn list(&self) -> Vec<Arc<dyn ScopeKind>> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Registers core's kinds: `all` and `thread`.
pub fn register_base(kinds: &ScopeKinds) {
    kinds.register(Arc::new(All)).expect("a new registry");
    kinds.register(Arc::new(Thread)).expect("a new registry");
}

/// Every scope `turn` sees for `use_`, kinds in section order, each kind's ids in its order.
pub fn visible(
    core: &Core,
    turn: &Turn<'_>,
    use_: Use,
) -> anyhow::Result<Vec<(ScopeRef, Visible)>> {
    let mut out = Vec::new();
    for kind in core.scopes.list() {
        for v in kind.visible(core, turn, use_)? {
            out.push((ScopeRef::new(kind.name(), v.id), v));
        }
    }
    Ok(out)
}

/// The scope's section; a kind not registered goes last and is read with the tools.
pub fn section(core: &Core, kind: &str) -> Section {
    core.scopes.get(kind).map_or(
        Section {
            order: i32::MAX,
            heading: "",
            prefix: false,
        },
        |k| k.section(),
    )
}

/// Err when `scope` is none of its kind's (`ScopeKind::check`) or the kind is not registered.
pub fn check(core: &Core, scope: ScopeRef) -> anyhow::Result<()> {
    core.scopes
        .get(scope.kind)
        .ok_or_else(|| anyhow::anyhow!("{} {} does not exist", scope.kind, scope.id))?
        .check(core, scope.id)
}

/// The bot of `turn` (the `bot` kind's id it sees); None in a thread of no bot or without the kind.
pub fn turn_bot(core: &Core, turn: &Turn<'_>) -> Option<i64> {
    let kind = core.scopes.get(BOT)?;
    Some(kind.visible(core, turn, Use::Tools).ok()?.first()?.id)
}

/// The kind's label of the scope (`ScopeKind::label`); None for a kind not registered.
pub fn label(core: &Core, scope: ScopeRef) -> Option<String> {
    core.scopes.get(scope.kind)?.label(core, scope.id)
}

/// A scope is gone (its owner was removed): deletes its memories and its tool list, then lets the kind clean up.
/// Its skills stay until the curation puts them away. Returns how many memories went.
pub fn forget(core: &Core, scope: ScopeRef) -> anyhow::Result<usize> {
    let n = crate::memory::delete_scope(core, scope)?;
    core.db.with(|c| {
        c.execute(
            "DELETE FROM tool_lists WHERE scope_kind = ?1 AND scope_id = ?2",
            rusqlite::params![scope.kind, scope.id],
        )?;
        c.execute(
            "DELETE FROM thread_scopes WHERE scope_kind = ?1 AND scope_id = ?2",
            rusqlite::params![scope.kind, scope.id],
        )?;
        Ok(())
    })?;
    if let Some(kind) = core.scopes.get(scope.kind) {
        kind.forget(core, scope.id)?;
    }
    Ok(n)
}

struct All;

impl ScopeKind for All {
    fn name(&self) -> &'static str {
        ALL
    }

    fn visible(&self, _: &Core, _: &Turn<'_>, _: Use) -> anyhow::Result<Vec<Visible>> {
        Ok(vec![Visible::new(0, "shared")])
    }

    fn section(&self) -> Section {
        Section {
            order: 20,
            heading: "shared by every conversation",
            prefix: true,
        }
    }
}

struct Thread;

impl ScopeKind for Thread {
    fn name(&self) -> &'static str {
        THREAD
    }

    /// Tool lists only: a thread has no memory and no skills of its own (design-thread-unification D4).
    fn visible(&self, _: &Core, turn: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>> {
        Ok(match use_ {
            Use::Tools => vec![Visible::new(turn.thread_id, "this conversation")],
            Use::Memory | Use::Skills => Vec::new(),
        })
    }

    fn section(&self) -> Section {
        Section {
            order: 50,
            heading: "this conversation",
            prefix: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_reads_back_as_written() {
        let s = ScopeRef::new("bot", 3);
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, r#"{"kind":"bot","id":3}"#);
        assert_eq!(serde_json::from_str::<ScopeRef>(&json).unwrap(), s);
        assert_eq!(
            ScopeRef::parse("o'clock", 1).sql("m"),
            "(m.scope_kind = 'o''clock' AND m.scope_id = 1)"
        );
    }
}
