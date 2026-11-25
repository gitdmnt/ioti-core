//! OWNER: CoreBots. The shared agent loop used by bots, issue workers, reviewers, compaction and the forget agent.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use router::{Content, Context, Llm, Model, StopReason, StreamOptions, ToolDef};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::Core;

#[derive(Clone, Debug)]
pub struct ToolCx {
    pub thread_id: i64,
    /// Working directory for file/shell tools (an issue worktree, or the data dir).
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
}

#[derive(Clone, Debug, Default)]
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub is_error: bool,
}

pub trait Tool: Send + Sync {
    fn def(&self) -> ToolDef;
    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput>;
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
pub async fn run(core: &Core, thread_id: i64, ctx: &mut Context, p: &LoopParams) -> anyhow::Result<StopReason> {
    let _ = (core, thread_id, ctx, p);
    todo!("CoreBots")
}
