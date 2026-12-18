//! The tool registry (design-crate-split 5.1): tool names to how a turn makes the tool, and the sources whose
//! names change by turn (MCP). `Core::open` registers the tools; a host adds its own or replaces one by name.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use futures::future::BoxFuture;

use crate::Core;
use crate::agent::Tool;
use crate::thread::Channel;
use crate::tools::lists::Allowed;

/// The turn a tool is made for.
pub struct Turn<'a> {
    pub thread_id: i64,
    /// The thread's channel; None: only the owner writes there.
    pub channel: Option<&'a Channel>,
    /// Who wrote the turn's input (`speakers.id`, the marks of its messages); empty for the owner, and for the
    /// tool definitions (design-crate-split 5.4.3).
    pub speakers: &'a [i64],
}

/// Makes a tool for a turn. A closure `|core, turn| Some(tool)` is one.
pub trait MakeTool: Send + Sync {
    /// None: the turn does not have the tool.
    fn make(&self, core: &Arc<Core>, turn: &Turn<'_>) -> Option<Arc<dyn Tool>>;
}

impl<F> MakeTool for F
where
    F: Fn(&Arc<Core>, &Turn<'_>) -> Option<Arc<dyn Tool>> + Send + Sync,
{
    fn make(&self, core: &Arc<Core>, turn: &Turn<'_>) -> Option<Arc<dyn Tool>> {
        self(core, turn)
    }
}

/// What a `ToolSource` gives: the tools, and a text for the prompt about them.
pub type Sourced = (Vec<Arc<dyn Tool>>, Option<String>);

/// Tools whose names are known only when asked (MCP servers).
pub trait ToolSource: Send + Sync {
    fn tools<'a>(&'a self, core: &'a Arc<Core>, turn: &'a Turn<'a>) -> BoxFuture<'a, Sourced>;
    fn names<'a>(
        &'a self,
        _core: &'a Arc<Core>,
        _turn: &'a Turn<'a>,
    ) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async { Vec::new() })
    }
}

#[derive(Default)]
pub struct ToolRegistry {
    makes: RwLock<BTreeMap<&'static str, Arc<dyn MakeTool>>>,
    /// The names a list may allow a group by besides its own (`register_group`).
    members: RwLock<BTreeMap<&'static str, Vec<String>>>,
    sources: RwLock<Vec<Arc<dyn ToolSource>>>,
}

impl ToolRegistry {
    /// Replaces a tool of the same name.
    pub fn register(&self, name: &'static str, make: Arc<dyn MakeTool>) {
        self.members.write().unwrap().remove(name);
        self.makes.write().unwrap().insert(name, make);
    }

    /// Registers a tool group (`ToolGroup`) that a list naming only some of `members` (its actions and their
    /// tools' names) still gives the turn, narrowed to them (`Tool::restrict`).
    pub fn register_group(
        &self,
        name: &'static str,
        members: Vec<String>,
        make: Arc<dyn MakeTool>,
    ) {
        self.register(name, make);
        self.members.write().unwrap().insert(name, members);
    }

    pub fn register_source(&self, source: Arc<dyn ToolSource>) {
        self.sources.write().unwrap().push(source);
    }

    /// Tool `name` for the turn; None when it is not registered or the turn does not have it.
    pub fn make(&self, name: &str, core: &Arc<Core>, turn: &Turn<'_>) -> Option<Arc<dyn Tool>> {
        let make = self.makes.read().unwrap().get(name).cloned()?;
        make.make(core, turn)
    }

    /// The registered tools of the turn that `allowed` permits, in name order: a group it permits only some
    /// members of comes narrowed to them.
    pub fn for_turn(
        &self,
        core: &Arc<Core>,
        turn: &Turn<'_>,
        allowed: &Allowed,
    ) -> Vec<Arc<dyn Tool>> {
        let makes: Vec<(bool, Arc<dyn MakeTool>)> = {
            let members = self.members.read().unwrap();
            (self.makes.read().unwrap().iter())
                .filter_map(|(name, make)| {
                    let narrow = !allowed.permits(name);
                    let some = || {
                        (members.get(name)).is_some_and(|m| m.iter().any(|n| allowed.permits(n)))
                    };
                    (!narrow || some()).then(|| (narrow, make.clone()))
                })
                .collect()
        };
        (makes.iter())
            .filter_map(|(narrow, m)| {
                let tool = m.make(core, turn)?;
                if *narrow {
                    tool.restrict(allowed)
                } else {
                    Some(tool)
                }
            })
            .collect()
    }

    /// The sources' tools of the turn that `allowed` permits, and the sources' texts for the prompt. A list that
    /// names registered tools (or members of registered groups) only asks no source.
    pub async fn from_sources(
        &self,
        core: &Arc<Core>,
        turn: &Turn<'_>,
        allowed: &Allowed,
    ) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
        let sources = {
            let makes = self.makes.read().unwrap();
            let members = self.members.read().unwrap();
            let registered = |n: &str| {
                makes.contains_key(n) || members.values().any(|m| m.iter().any(|x| x == n))
            };
            if (allowed.0.as_ref()).is_some_and(|a| a.iter().all(|n| registered(n))) {
                return Default::default();
            }
            self.sources.read().unwrap().clone()
        };
        let (mut tools, mut texts) = (Vec::new(), Vec::new());
        for source in sources {
            let (found, text) = source.tools(core, turn).await;
            tools.extend(found.into_iter().filter_map(|t| {
                t.restrict(allowed)
                    .or_else(|| allowed.permits(&t.def().name).then_some(t))
            }));
            texts.extend(text);
        }
        (tools, texts)
    }

    /// The registered names and those the sources give for the turn, sorted.
    pub async fn names(&self, core: &Arc<Core>, turn: &Turn<'_>) -> Vec<String> {
        let mut names: Vec<String> = self
            .makes
            .read()
            .unwrap()
            .keys()
            .map(|n| n.to_string())
            .collect();
        let (sourced, _) = self.from_sources(core, turn, &Allowed::default()).await;
        names.extend(
            sourced
                .iter()
                .map(|t| t.def().name)
                .filter(|n| n != "mcp_list" && n != "mcp_call"),
        );
        let sources = self.sources.read().unwrap().clone();
        for source in sources {
            names.extend(source.names(core, turn).await);
        }
        names.sort();
        names.dedup();
        names
    }
}
