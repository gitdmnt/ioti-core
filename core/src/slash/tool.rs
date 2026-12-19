//! `/tool` (design-crate-split 5.4.4): shows the tools of the conversation it is typed in, or shows and changes one
//! scope's tool list (`tools::lists`). Without a scope it goes to `CommandCx::default_scope`. The answer goes back
//! where it was typed; no model is asked and nothing goes into the thread.

use std::sync::Arc;

use super::CommandCx;
use crate::i18n::{Lang, Msg};
use crate::scopes::{self, ScopeRef};
use crate::tools::lists;
use crate::{Core, thread};

/// The answer to `/tool <args>` in `cx`. Err only when the database fails; a wrong command is answered.
pub async fn run(
    core: &Arc<Core>,
    cx: &CommandCx,
    args: &str,
    lang: Lang,
) -> anyhow::Result<String> {
    let words: Vec<&str> = args.split_whitespace().collect();
    let (scope, rest) = match words.first() {
        None => return show(core, cx, lang).await,
        Some(&("add" | "remove" | "reset")) => (cx.default_scope, &words[..]),
        Some(kind) => {
            let Some(k) = core.scopes.get(kind) else {
                let known: Vec<&str> = core.scopes.list().iter().map(|k| k.name()).collect();
                return Ok(Msg::ToolUnknownKind {
                    kind,
                    known: &known.join(", "),
                }
                .text(lang));
            };
            match words.get(1).and_then(|w| w.parse::<i64>().ok()) {
                Some(id) => (ScopeRef::new(k.name(), id), &words[2..]),
                None if k.name() == scopes::ALL => (ScopeRef::ALL, &words[1..]),
                None => return Ok(Msg::ToolUsage.text(lang)),
            }
        }
    };
    let label = label(scope);
    let now = lists::get(core, scope)?;
    let (verb, names) = match rest.split_first() {
        None => {
            return Ok(match now {
                Some(l) => Msg::ToolScopeList {
                    scope: &label,
                    names: &l.join(", "),
                }
                .text(lang),
                None => Msg::ToolScopeNoList { scope: &label }.text(lang),
            });
        }
        Some((verb, names)) => (*verb, names),
    };
    let mut text = match (verb, names.is_empty()) {
        ("reset", true) => {
            lists::set(core, scope, None)?;
            Msg::ToolReset { scope: &label }.text(lang)
        }
        ("add" | "remove", false) => {
            // The registry's names and the sources' for this conversation (MCP: those it gives now).
            let channel = thread::channel(core, cx.thread_id)?;
            let known = core
                .tools
                .names(core, &crate::turns::turn_of(cx.thread_id, channel.as_ref()))
                .await;
            let in_list = |n: &str| now.as_ref().is_some_and(|l| l.iter().any(|x| x == n));
            // `all` means every tool: `add all` adds each known one, `remove all` empties the list.
            let all = names == ["all"];
            // A name that is gone from the registry may still be removed from a list.
            if let Some(bad) = names.iter().find(|n| {
                !all && !known.iter().any(|k| k == *n) && !(verb == "remove" && in_list(n))
            }) {
                return Ok(Msg::ToolUnknownName {
                    name: bad,
                    known: &known.join(", "),
                }
                .text(lang));
            }
            let names: Vec<String> = match (all, verb) {
                (true, "add") => known.clone(),
                (true, _) => now.clone().unwrap_or_else(|| known.clone()),
                (false, _) => names.iter().map(|n| n.to_string()).collect(),
            };
            let joined = names.join(", ");
            if verb == "add" {
                let mut list = now.clone().unwrap_or_default();
                for n in names {
                    if !list.contains(&n) {
                        list.push(n);
                    }
                }
                lists::set(core, scope, Some(&list))?;
                let mut t = Msg::ToolAdded {
                    scope: &label,
                    names: &joined,
                    fresh: now.is_none(),
                }
                .text(lang);
                if scope.kind == scopes::THREAD && thread::has_channel(core, scope.id)? {
                    t.push('\n');
                    t.push_str(&Msg::ToolChannelWarning { names: &joined }.text(lang));
                }
                t
            } else {
                let mut list = if all {
                    Vec::<String>::new()
                } else {
                    now.clone().unwrap_or(known)
                };
                list.retain(|n| !names.contains(n));
                lists::set(core, scope, Some(&list))?;
                Msg::ToolRemoved {
                    scope: &label,
                    names: &joined,
                    empty: list.is_empty(),
                }
                .text(lang)
            }
        }
        _ => return Ok(Msg::ToolUsage.text(lang)),
    };
    if scope.kind == scopes::ALL {
        text.push('\n');
        text.push_str(&Msg::ToolAllEverywhere.text(lang));
    }
    Ok(text)
}

/// Returns the available and unavailable tools for the conversation.
async fn show(core: &Arc<Core>, cx: &CommandCx, lang: Lang) -> anyhow::Result<String> {
    let in_effect = crate::turns::tool_names(core, cx.thread_id).await?;
    let channel = thread::channel(core, cx.thread_id)?;
    let implemented = core
        .tools
        .names(core, &crate::turns::turn_of(cx.thread_id, channel.as_ref()))
        .await;
    let unavailable: Vec<String> = implemented
        .into_iter()
        .filter(|name| !in_effect.contains(name))
        .collect();
    let quoted = |names: &[String]| {
        names
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    Ok(Msg::ToolsShown {
        available: &quoted(&in_effect),
        unavailable: &quoted(&unavailable),
    }
    .text(lang))
}

/// `thread 42`; `all` for the one scope of its kind.
fn label(scope: ScopeRef) -> String {
    if scope == ScopeRef::ALL {
        scopes::ALL.into()
    } else {
        format!("{} {}", scope.kind, scope.id)
    }
}
