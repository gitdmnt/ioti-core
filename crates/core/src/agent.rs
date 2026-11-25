//! OWNER: CoreBots. The shared agent loop used by bots, issue workers, reviewers, compaction and the forget agent.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use futures::future::BoxFuture;
use router::{Content, Context, Event, Llm, Message, Model, RequestMetrics, StopReason, StreamOptions, ToolDef, Usage};
use rusqlite::params;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{Core, CoreEvent, now_ms, prefix, stats, thread};

/// Tool results larger than this are spilled to `data_dir/tool-outputs/<thread_id>/<call_id>.txt`.
const SPILL_BYTES: usize = 12 * 1024;
/// How much of a spilled result stays inline.
const SPILL_HEAD: usize = 4 * 1024;

#[derive(Clone, Debug)]
pub struct ToolCx {
    pub thread_id: i64,
    /// Working directory for file/shell tools (an issue worktree, or the data dir).
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    /// This thread's spilled tool outputs, readable by `read`/`grep` besides `cwd`.
    /// `run` always sets it (`data_dir/tool-outputs/<thread_id>`); construct with `None`.
    pub spill_dir: Option<PathBuf>,
}

/// Where oversized tool results of a thread are written.
pub fn spill_dir(core: &Core, thread_id: i64) -> PathBuf {
    core.data_dir.join("tool-outputs").join(thread_id.to_string())
}

#[derive(Clone, Debug, Default)]
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self { content: vec![Content::Text { text: text.into() }], is_error: false }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { content: vec![Content::Text { text: text.into() }], is_error: true }
    }
}

pub trait Tool: Send + Sync {
    fn def(&self) -> ToolDef;
    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput>;
}

/// Tool definitions sorted by name (providers serialize tools first; order changes bust the cache).
pub fn tool_defs(tools: &[Arc<dyn Tool>]) -> Vec<ToolDef> {
    let mut defs: Vec<ToolDef> = tools.iter().map(|t| t.def()).collect();
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    defs
}

/// Stats attribution for every request the loop makes.
#[derive(Clone, Debug, Default)]
pub struct Attribution {
    /// bot|worker|forget|review|compaction|memory
    pub thread_kind: String,
    pub bot_id: Option<i64>,
    pub project_id: Option<i64>,
    pub issue_id: Option<i64>,
}

pub struct LoopParams {
    pub llm: Arc<dyn Llm>,
    pub model: Model,
    /// Fixed for the whole thread lifetime (never add/remove between turns).
    pub tools: Vec<Arc<dyn Tool>>,
    pub opts: StreamOptions,
    pub max_steps: usize,
    pub tool_cx: ToolCx,
    pub attribution: Attribution,
}

/// Streams model turns and executes tool calls until the model stops, `max_steps` is hit, or cancelled.
/// Appends every message to the thread (`thread::append_message`), emits `CoreEvent::Stream`,
/// and records stats (`stats::record_request`, `stats::record_tool`). `ctx.messages` is kept in sync.
///
/// Resumable: if `ctx.messages` ends with tool calls that have no results (crash mid-step), those run first.
/// While running, `journal` holds a row for the thread; it is removed when `run` returns.
/// Returns `ToolUse` when `max_steps` ran out, `Aborted` on cancel (also when a tool cancels `tool_cx.cancel`).
pub async fn run(core: &Core, thread_id: i64, ctx: &mut Context, p: &LoopParams) -> anyhow::Result<StopReason> {
    let result = run_steps(core, thread_id, ctx, p).await;
    core.db.with(|c| {
        c.execute("DELETE FROM journal WHERE thread_id = ?1", [thread_id])?;
        Ok(())
    })?;
    result
}
