//! skill: reads a skill, and renames one (design-skills 5.3 and 7.8). Skills are written with the file tools.

use std::sync::Arc;

use futures::future::BoxFuture;
use ioti_router::ToolDef;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse;
use crate::Core;
use crate::agent::{Tool, ToolCx, ToolOutput};
use crate::skills::{self, View};

pub const READ: &str = "skill";

/// Reads a skill the bot or its task sees, and with `rename` renames one. In a channel (`rename` false) it only
/// reads: whoever talks there could use it.
pub struct Read {
    pub core: Arc<Core>,
    pub view: View,
    pub rename: bool,
}

#[derive(Deserialize)]
struct ReadArgs {
    name: String,
    file: Option<String>,
    action: Option<String>,
    new_name: Option<String>,
}

fn read_schema(rename: bool) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "The skill's name, as in the Skills list of your prompt." },
            "file": { "type": "string", "description": "A supporting file of the skill, relative to its directory (listed when you read the skill). Default: the skill itself." }
        },
        "required": ["name"]
    });
    if rename {
        let props = schema["properties"].as_object_mut().expect("an object");
        props.insert(
            "action".into(),
            json!({ "type": "string", "enum": ["read", "rename"],
                "description": "read (default): read the skill. rename: give it the name `new_name`. Its directory, the `name` in its SKILL.md and the places other skills name it change together, and the user's settings and its read count stay with it. Never rename a skill with `mv`." }),
        );
        props.insert(
            "new_name".into(),
            json!({ "type": "string", "description": "rename only. The new name: lowercase letters, digits and hyphens." }),
        );
    }
    schema
}

impl Tool for Read {
    fn def(&self) -> ToolDef {
        let mut description = String::from(
            "Read a skill: a document on how to do one kind of work. Returns its text, its directory \
             (for scripts you run with `bash`) and its other files. Read the skill that matches your task before you start.",
        );
        if self.rename {
            description.push_str(
                " With `action: rename` it renames a skill. To create or change a skill, write its files with the \
                 file tools; read `ioti-skill-writing` first.",
            );
        }
        ToolDef {
            name: READ.into(),
            description,
            parameters: read_schema(self.rename),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: ReadArgs = match parse(READ, args, &read_schema(self.rename)) {
                Ok(a) => a,
                Err(e) => return e,
            };
            match (a.action.as_deref().unwrap_or("read"), self.rename) {
                ("read", _) => match skills::read(
                    &self.core,
                    self.view,
                    Some(cx.thread_id),
                    &a.name,
                    a.file.as_deref(),
                ) {
                    Ok(text) => ToolOutput::text(text),
                    Err(e) => ToolOutput::error(e),
                },
                ("rename", true) => match self.rename(&a) {
                    Ok(text) => ToolOutput::text(text),
                    Err(e) => ToolOutput::error(format!("{e:#}")),
                },
                (other, _) => {
                    ToolOutput::error(format!("`action` is `read` or `rename`, not `{other}`"))
                }
            }
        })
    }
}

impl Read {
    fn rename(&self, a: &ReadArgs) -> anyhow::Result<String> {
        let new = a
            .new_name
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("`new_name` is needed for rename"))?;
        let skill = skills::find(&self.core, self.view, &a.name).map_err(anyhow::Error::msg)?;
        let done = skills::rename(&self.core, &skill, new)?;
        let mut out = format!(
            "Renamed `{}` to `{}`: {}.",
            skill.name, done.skill.name, done.skill.dir
        );
        if let Some(p) = &done.skill.problem {
            out.push_str(&format!(" It does not load: {p}."));
        }
        if !done.fixed.is_empty() {
            out.push_str(&format!(
                " The old name was rewritten in: {}.",
                done.fixed.join(", ")
            ));
        }
        if !done.unfixed.is_empty() {
            out.push_str(&format!(
                " Still naming `{}` (change them yourself): {}.",
                skill.name,
                done.unfixed.join(", ")
            ));
        }
        Ok(out)
    }
}
