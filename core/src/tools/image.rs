//! `image_generate`: generate images with the bot's `image` role model (M8) and save them as files.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use ioti_router::{ImageRequest, ImageResult, Message, StopReason, ToolDef};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{parse, resolve};
use crate::Core;
use crate::agent::{Attribution, Tool, ToolCx, ToolOutput, spill_dir};
use crate::{bots, stats};

pub const NAME: &str = "image_generate";
/// The role whose model this tool uses (built in, see `roles::BUILTIN`); it never falls back to a chat model.
pub const ROLE: &str = "image";
const MAX_IMAGES: u32 = 4;

pub struct ImageGenerate {
    pub core: Arc<Core>,
    pub bot_id: i64,
}

#[derive(Deserialize)]
struct Args {
    prompt: String,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    n: Option<u32>,
    #[serde(default)]
    dir: Option<String>,
}

pub(super) fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": {
                "type": "string",
                "description": "What to draw: subject, style, composition, colors, any text to render."
            },
            "size": {
                "type": "string",
                "description": "`WIDTHxHEIGHT` (e.g. 1024x1024, 1536x1024, 1024x1536) or an aspect ratio (e.g. 16:9). Default: the model's own."
            },
            "quality": {
                "type": "string",
                "enum": ["low", "medium", "high", "auto"],
                "description": "OpenAI image models only. Default: auto."
            },
            "n": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_IMAGES,
                "description": "Number of images. Default 1."
            },
            "dir": {
                "type": "string",
                "description": "Also copy the images into this directory of the working directory (created if missing)."
            }
        },
        "required": ["prompt"]
    })
}

pub(super) const DESCRIPTION: &str = "Generate images from a text prompt with this bot's image model and save them as \
files. Returns the saved paths; the user sees the images in the chat. Each call costs money, so write one \
complete prompt instead of trying many variations.";

impl Tool for ImageGenerate {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: NAME.into(),
            description: DESCRIPTION.into(),
            parameters: schema(),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let a: Args = match parse(NAME, args, &schema()) {
                Ok(a) => a,
                Err(e) => return e,
            };
            self.run(a, cx).await.unwrap_or_else(|e| e)
        })
    }
}

impl ImageGenerate {
    async fn run(&self, a: Args, cx: &ToolCx) -> Result<ToolOutput, ToolOutput> {
        if a.prompt.trim().is_empty() {
            return Err(ToolOutput::error(
                "`prompt` is empty. Describe the image to generate.",
            ));
        }
        let bot =
            bots::get(&self.core, self.bot_id).map_err(|e| ToolOutput::error(format!("{e:#}")))?;
        let model_ref_ = image_model(&bot).ok_or_else(|| {
            ToolOutput::error(
                "No image model is set for this bot. Ask the user to pick one for the `image` role \
                 (bot editor, Model roles), then call again.",
            )
        })?;
        let model = self.core.catalog.get(&model_ref_).ok_or_else(|| {
            ToolOutput::error(format!(
                "The `image` role's model `{model_ref_}` is not in the catalog. Ask the user to pick another one."
            ))
        })?;
        let copy_dir = match a.dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            Some(d) => Some(resolve(cx, d)?),
            None => None,
        };
        let req = ImageRequest {
            prompt: a.prompt,
            size: a.size.filter(|s| !s.trim().is_empty()),
            quality: a.quality.filter(|q| !q.trim().is_empty()),
            count: a.n.unwrap_or(1).clamp(1, MAX_IMAGES),
            cancel: Some(cx.cancel.clone()),
        };
        let result = self.core.llm.generate_image(&model, &req).await;
        self.record(&model, &result, cx.thread_id);
        let out = result.map_err(|e| {
            ToolOutput::error(format!("Image generation with {model_ref_} failed: {e:#}"))
        })?;
        let dir = cx
            .spill_dir
            .clone()
            .unwrap_or_else(|| spill_dir(&self.core, cx.thread_id));
        let saved = save(&dir, &out, copy_dir.as_deref())
            .map_err(|e| ToolOutput::error(format!("Saving the images failed: {e:#}")))?;
        let mut text = format!(
            "Generated {} image{} with {model_ref_}",
            out.images.len(),
            if out.images.len() == 1 { "" } else { "s" }
        );
        if let Some(m) = out.model.as_deref().filter(|m| *m != model.id) {
            text.push_str(&format!(" (the provider ran {m})"));
        }
        text.push_str(":\n");
        text.push_str(&saved.join("\n"));
        if let Some(t) = &out.text {
            text.push_str(&format!("\n\nModel text: {t}"));
        }
        Ok(ToolOutput::text(text))
    }

    fn record(
        &self,
        model: &ioti_router::Model,
        result: &anyhow::Result<ImageResult>,
        thread_id: i64,
    ) {
        // A call from a task counts for the task's project.
        let project_id = self
            .core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT project_id FROM tasks WHERE thread_id = ?1",
                    [thread_id],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten())
            })
            .unwrap_or_default();
        record(&self.core, self.bot_id, project_id, model, result);
    }
}

/// One stats row per image request: provider, model, tokens, cost and errors (never the prompt). The row
/// has no thread, so it never becomes the previous request that a thread's next one is compared with for
/// cache breaks.
pub(crate) fn record(
    core: &Core,
    bot_id: i64,
    project_id: Option<i64>,
    model: &ioti_router::Model,
    result: &anyhow::Result<ImageResult>,
) {
    let (usage, metrics, stop_reason) = match result {
        Ok(out) => (out.usage, out.metrics.clone(), StopReason::Stop),
        Err(_) => (Default::default(), Default::default(), StopReason::Error),
    };
    let message = Message::Assistant {
        content: Vec::new(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        api: model.api.clone(),
        usage,
        stop_reason,
        error: None,
        timestamp: crate::now_ms(),
    };
    let attribution = Attribution {
        thread_kind: "image".into(),
        scope: Some(project_id.map_or(crate::bots::scope(bot_id), crate::projects::scope)),
    };
    let r = stats::record_request(
        core,
        &stats::RequestRecord {
            thread_id: None,
            attribution: &attribution,
            model,
            message: &message,
            metrics: &metrics,
            sections: &Default::default(),
            prefix_hashes: &Default::default(),
        },
    );
    if let Err(e) = r {
        tracing::warn!("record image request: {e:#}");
    }
}

/// `provider/id` of the bot's `image` role. Unlike other roles it never falls back to the bot's chat
/// model, so it is read from the table directly instead of through `roles::for_bot`.
pub fn image_model(bot: &bots::Bot) -> Option<String> {
    bot.model_roles.get(ROLE).and_then(|s| s.model.clone())
}

/// Writes the images under `dir` (the thread's tool outputs, which forget cleans up with the message
/// naming them) and copies them into `copy` when set. Returns the paths, tool outputs first.
fn save(dir: &Path, out: &ImageResult, copy: Option<&Path>) -> anyhow::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    if let Some(c) = copy {
        std::fs::create_dir_all(c)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut paths = Vec::new();
    let mut copies = Vec::new();
    for (i, img) in out.images.iter().enumerate() {
        let ext = match img.mime_type.as_str() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "png",
        };
        let name = format!("image-{stamp}-{}.{ext}", i + 1);
        let path: PathBuf = dir.join(&name);
        std::fs::write(&path, &img.data)?;
        paths.push(path.display().to_string());
        if let Some(c) = copy {
            let to = c.join(&name);
            std::fs::write(&to, &img.data)?;
            copies.push(to.display().to_string());
        }
    }
    if !copies.is_empty() {
        paths.push(format!("Copies:\n{}", copies.join("\n")));
    }
    Ok(paths)
}

/// Bytes of a local image for the transcript: what this tool saved (`tool-outputs`) or a Markdown image in
/// a bot's reply from its working directory (`bots`), the images a Discord reply attaches. Only image
/// files there are served, so the UI cannot read arbitrary files through it.
pub fn read_output(core: &Core, path: &str) -> anyhow::Result<Vec<u8>> {
    let path = Path::new(path.strip_prefix("file://").unwrap_or(path)).canonicalize()?;
    let inside = ["tool-outputs", "bots"]
        .iter()
        .filter_map(|d| core.data_dir.join(d).canonicalize().ok())
        .any(|root| path.starts_with(root));
    anyhow::ensure!(inside, "not a tool output: {}", path.display());
    let data = std::fs::read(&path)?;
    anyhow::ensure!(
        ioti_router::sniff_image(&data).is_some(),
        "not an image: {}",
        path.display()
    );
    Ok(data)
}
