//! Tool groups: several tools behind one name, each an `action` of it. The definition lists the actions in one line
//! each; a call without `action` returns their full definitions, so their schemas reach the model only when it asks.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::{Content, ToolDef};
use serde_json::{Value, json};

use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::tools::lists::Allowed;

/// One action of a group: the tool a call with `action` runs.
#[derive(Clone)]
pub struct Action {
    pub action: &'static str,
    /// One line for the group's description.
    pub summary: &'static str,
    pub tool: Arc<dyn Tool>,
}

/// Tools behind one name: `{"action": .., "args": {..}}` runs the action's tool with `args`.
#[derive(Clone)]
pub struct ToolGroup {
    pub name: &'static str,
    pub summary: &'static str,
    pub actions: Vec<Action>,
}

impl ToolGroup {
    pub fn new(name: &'static str, summary: &'static str, actions: Vec<Action>) -> Self {
        Self {
            name,
            summary,
            actions,
        }
    }

    /// The full definition of `a`, as a call without `action` returns it.
    fn detail(a: &Action) -> Value {
        let def = a.tool.def();
        json!({
            "action": a.action,
            "tool": def.name,
            "description": def.description,
            "parameters": def.parameters,
        })
    }

    fn pretty(v: &Value) -> String {
        serde_json::to_string_pretty(v).unwrap_or_default()
    }

    /// The error for a bad call of `a`, with its definition.
    fn invalid(&self, a: &Action, why: &str) -> ToolOutput {
        ToolOutput::error(format!(
            "{why}\nCall `{}` again with `action` \"{}\" and `args` matching this definition:\n{}",
            self.name,
            a.action,
            Self::pretty(&Self::detail(a))
        ))
    }

    /// Up to 3 actions closest to `wanted`: the same after removing `<group>_`, then containing it or contained
    /// in it, then by edit distance.
    fn similar(&self, wanted: &str) -> Vec<&Action> {
        let wanted = wanted.trim().to_lowercase();
        let prefix = format!("{}_", self.name);
        let wanted = wanted.strip_prefix(&prefix).unwrap_or(&wanted);
        let mut scored: Vec<(usize, &Action)> = (self.actions.iter())
            .filter_map(|a| {
                let name = a.action;
                let score = if name == wanted {
                    0
                } else if name.contains(wanted) || wanted.contains(name) {
                    1
                } else {
                    let d = levenshtein(name, wanted);
                    if d > name.len().max(wanted.len()) / 2 {
                        return None;
                    }
                    1 + d
                };
                Some((score, a))
            })
            .collect();
        scored.sort_by_key(|(score, _)| *score);
        scored.into_iter().take(3).map(|(_, a)| a).collect()
    }

    fn unknown(&self, wanted: &str) -> ToolOutput {
        let found = self.similar(wanted);
        let mut text = format!("`{}` has no action \"{wanted}\".", self.name);
        if !found.is_empty() {
            let defs: Vec<Value> = found.iter().map(|a| Self::detail(a)).collect();
            text.push_str(&format!(
                " Did you mean one of these?\n{}",
                Self::pretty(&Value::Array(defs))
            ));
        }
        if found.len() < 2 {
            let names: Vec<&str> = self.actions.iter().map(|a| a.action).collect();
            text.push_str(&format!("\nAvailable actions: {}.", names.join(", ")));
        }
        ToolOutput::error(text)
    }
}

/// Edit distance between `a` and `b`, by characters.
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Whether `out` is a tool's answer to arguments it could not take (`tools::parse`, a missing field).
fn bad_args(out: &ToolOutput) -> bool {
    out.is_error
        && out.content.iter().any(|c| match c {
            Content::Text { text } => {
                text.starts_with("Invalid arguments for `") || text.ends_with("is required.")
            }
            _ => false,
        })
}

impl Tool for ToolGroup {
    fn def(&self) -> ToolDef {
        let lines: Vec<String> = (self.actions.iter())
            .map(|a| format!("- {}: {}", a.action, a.summary))
            .collect();
        ToolDef {
            name: self.name.into(),
            description: format!(
                "{}\nActions:\n{}\nCall with `action` and its arguments in `args`. Call without `action` to get \
                 every action's description and parameter schema.",
                self.summary,
                lines.join("\n")
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "description": "The action to run. Omit to get every action's definition." },
                    "args": { "type": "object", "description": "The action's arguments." }
                }
            }),
        }
    }

    fn restrict(&self, allowed: &Allowed) -> Option<Arc<dyn Tool>> {
        if allowed.permits(self.name) {
            return Some(Arc::new(self.clone()));
        }
        let actions: Vec<Action> = (self.actions.iter())
            .filter(|a| allowed.permits(a.action) || allowed.permits(&a.tool.def().name))
            .cloned()
            .collect();
        (!actions.is_empty()).then(|| Arc::new(Self { actions, ..*self }) as Arc<dyn Tool>)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            if action.is_empty() {
                let defs: Vec<Value> = self.actions.iter().map(Self::detail).collect();
                return ToolOutput::text(Self::pretty(&Value::Array(defs)));
            }
            let Some(a) = self.actions.iter().find(|a| a.action == action) else {
                return self.unknown(action);
            };
            let inner = match args.get("args") {
                None | Some(Value::Null) => json!({}),
                Some(v @ Value::Object(_)) => v.clone(),
                Some(_) => return self.invalid(a, "`args` must be an object."),
            };
            let def = a.tool.def();
            let missing: Vec<&str> = (def.parameters["required"].as_array())
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|k| inner.get(k).is_none_or(Value::is_null))
                .collect();
            if !missing.is_empty() {
                return self.invalid(
                    a,
                    &format!("`args` lacks required `{}`.", missing.join("`, `")),
                );
            }
            let out = a.tool.call(inner, cx).await;
            if bad_args(&out) {
                let why = (out.content.iter())
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return self.invalid(a, &why);
            }
            out
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Echoes its arguments; `n` is required, a string `n` is rejected like `tools::parse` does.
    struct Echo(&'static str);

    impl Tool for Echo {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: self.0.into(),
                description: format!("Echo {}.", self.0),
                parameters: json!({
                    "type": "object",
                    "properties": { "n": { "type": "integer" } },
                    "required": ["n"]
                }),
            }
        }

        fn call<'a>(&'a self, args: Value, _cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async move {
                if args["n"].is_string() {
                    return ToolOutput::error(format!(
                        "Invalid arguments for `{}`: n is a string.",
                        self.0
                    ));
                }
                ToolOutput::text(format!("{} {}", self.0, args))
            })
        }
    }

    fn group() -> ToolGroup {
        let action = |action, tool| Action {
            action,
            summary: "one line",
            tool: Arc::new(Echo(tool)),
        };
        ToolGroup::new(
            "memory",
            "Your memory.",
            vec![
                action("search", "memory_search"),
                action("get", "memory_get"),
                action("remove", "memory_remove"),
            ],
        )
    }

    fn cx() -> ToolCx {
        ToolCx {
            thread_id: 1,
            cwd: std::env::temp_dir(),
            cancel: tokio_util::sync::CancellationToken::new(),
            spill_dir: None,
            model: None,
            writable: Vec::new(),
        }
    }

    fn text(out: &ToolOutput) -> String {
        match &out.content[0] {
            Content::Text { text } => text.clone(),
            _ => String::new(),
        }
    }

    async fn call(g: &dyn Tool, args: Value) -> ToolOutput {
        g.call(args, &cx()).await
    }

    #[test]
    fn def_lists_actions_with_minimal_parameters() {
        let def = group().def();
        assert_eq!(def.name, "memory");
        assert!(def.description.contains("- search: one line"));
        assert!(def.description.contains("without `action`"));
        let props = def.parameters["properties"].as_object().unwrap();
        assert_eq!(
            props.keys().collect::<Vec<_>>(),
            ["action", "args"].iter().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn no_action_returns_every_definition() {
        for args in [json!({}), json!({"action": ""})] {
            let out = call(&group(), args).await;
            assert!(!out.is_error);
            let defs: Vec<Value> = serde_json::from_str(&text(&out)).unwrap();
            assert_eq!(defs.len(), 3);
            assert_eq!(defs[1]["action"], "get");
            assert_eq!(defs[1]["tool"], "memory_get");
            assert_eq!(defs[1]["parameters"]["required"][0], "n");
        }
    }

    #[tokio::test]
    async fn unknown_action_suggests_similar_definitions() {
        let out = call(&group(), json!({"action": "memory_serch"})).await;
        assert!(out.is_error);
        let t = text(&out);
        assert!(t.contains("\"action\": \"search\""), "{t}");
        assert!(t.contains("\"parameters\""), "{t}");
        assert!(!t.contains("\"action\": \"remove\""), "{t}");
        let out = call(&group(), json!({"action": "zzzzzzzz"})).await;
        let t = text(&out);
        assert!(out.is_error && t.contains("Available actions: search, get, remove."));
        assert_eq!(group().similar("memory_get")[0].action, "get");
        assert_eq!(group().similar("rem")[0].action, "remove");
    }

    #[tokio::test]
    async fn runs_the_action_and_explains_bad_arguments() {
        let out = call(&group(), json!({"action": "get", "args": {"n": 1}})).await;
        assert!(!out.is_error);
        assert_eq!(text(&out), "memory_get {\"n\":1}");
        for args in [
            json!({"action": "get", "args": 3}),
            json!({"action": "get"}),
            json!({"action": "get", "args": {"n": "x"}}),
        ] {
            let out = call(&group(), args.clone()).await;
            let t = text(&out);
            assert!(out.is_error, "{args}");
            assert!(
                t.contains("\"tool\": \"memory_get\"") && t.contains("\"required\""),
                "{t}"
            );
        }
    }

    #[tokio::test]
    async fn restrict_by_group_action_or_tool_name() {
        let allow = |names: &[&str]| {
            Allowed(Some(
                names.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>(),
            ))
        };
        let actions = |t: Option<Arc<dyn Tool>>| -> Vec<String> {
            let out = futures::executor::block_on(t.unwrap().call(json!({}), &cx()));
            let defs: Vec<Value> = serde_json::from_str(&text(&out)).unwrap();
            defs.iter()
                .map(|d| d["action"].as_str().unwrap().to_string())
                .collect()
        };
        let g = group();
        assert_eq!(actions(g.restrict(&allow(&["memory"]))).len(), 3);
        assert_eq!(actions(g.restrict(&Allowed::default())).len(), 3);
        assert_eq!(
            actions(g.restrict(&allow(&["memory_search", "get"]))),
            ["search", "get"]
        );
        assert!(g.restrict(&allow(&["read"])).is_none());
        let only = g.restrict(&allow(&["memory_get"])).unwrap();
        assert!(!only.def().description.contains("- search"));
        let out = call(&*only, json!({"action": "search", "args": {"n": 1}})).await;
        assert!(out.is_error);
    }
}
