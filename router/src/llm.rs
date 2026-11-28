//! OWNER: RouterCore. `Router: Llm`: resolves credentials, shapes the context for them and hands the
//! request to the wire layer (`crate::wire`) or the Cloud Code Assist adapter (`crate::gemini_cli`).

#[cfg(test)]
mod tests;

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::{Future, StreamExt, stream};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::auth::{ResolvedAuth, request_headers};
use crate::catalog::Compat;
use crate::judge::{JudgeRequest, JudgeResult};
use crate::wire::{self, Run, with_cancel};
use crate::{
    AuthStore, Catalog, Content, Context, Event, EventStream, ImageRequest, ImageResult, Llm,
    Model, StopReason, StreamOptions, SystemBlock, model_ref,
};

pub use crate::wire::cost;

pub struct Router {
    pub catalog: Arc<Catalog>,
    pub auth: Arc<AuthStore>,
}

impl Router {
    pub fn new(catalog: Arc<Catalog>, auth: Arc<AuthStore>) -> anyhow::Result<Self> {
        Ok(Self { catalog, auth })
    }
}

impl Llm for Router {
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
        if model.provider == "antigravity-cli" && model.api == "antigravity-acp" {
            let sessions = self.auth.agy.clone();
            let auth = self.auth.clone();
            let model = model.clone();
            let ctx = ctx.clone();
            let opts = opts.clone();
            return drive(move |tx| async move {
                crate::antigravity_cli::stream(sessions, auth, model, ctx, opts, tx).await;
            });
        }
        let auth = self.auth.clone();
        let auth_model = model.clone();
        let resolve = async move { auth.resolve(&auth_model).await };
        let compat = self.catalog.compat(model);
        drive(produce(
            model.clone(),
            compat,
            ctx.clone(),
            opts.clone(),
            resolve,
        ))
    }

    fn generate_image<'a>(
        &'a self,
        model: &'a Model,
        req: &'a ImageRequest,
    ) -> BoxFuture<'a, anyhow::Result<ImageResult>> {
        Box::pin(wire::images::generate(
            &self.catalog,
            &self.auth,
            model,
            req,
        ))
    }

    fn judge<'a>(
        &'a self,
        model: &'a Model,
        req: &'a JudgeRequest,
    ) -> BoxFuture<'a, anyhow::Result<JudgeResult>> {
        Box::pin(wire::systemone::judge(&self.auth, model, req))
    }
}

/// Runs `producer` inline while the returned stream is polled (no spawn, so no runtime needed at call time).
fn drive<F>(producer: impl FnOnce(UnboundedSender<Event>) -> F) -> EventStream
where
    F: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = unbounded_channel();
    let mut fut = Some(Box::pin(producer(tx)));
    Box::pin(stream::poll_fn(move |cx| {
        if let Some(f) = fut.as_mut()
            && f.as_mut().poll(cx).is_ready()
        {
            fut = None;
        }
        rx.poll_recv(cx)
    }))
}

type Producer = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

fn produce<R>(
    model: Model,
    compat: Compat,
    ctx: Context,
    opts: StreamOptions,
    resolve: R,
) -> impl FnOnce(UnboundedSender<Event>) -> Producer
where
    R: Future<Output = anyhow::Result<ResolvedAuth>> + Send + 'static,
{
    move |tx| {
        Box::pin(async move {
            let mut run = Run::new(tx, model);
            run.send(Event::Start);
            if run.model.is_judge() {
                let m = model_ref(&run.model);
                return run.fail(
                    Vec::new(),
                    StopReason::Error,
                    format!("{m} is a judge-only model: it answers typed questions for the judge role and cannot chat"),
                );
            }
            let mut auth = match with_cancel(&opts.cancel, resolve).await {
                None => return run.fail(Vec::new(), StopReason::Aborted, "aborted".into()),
                Some(Err(e)) => return run.fail(Vec::new(), StopReason::Error, format!("{e:#}")),
                Some(Ok(a)) => a,
            };
            let ctx = with_tail_reminder(ctx, &opts);
            if run.model.api == "google-gemini-cli" {
                let mut inner = crate::gemini_cli::stream(&run.model, &compat, &ctx, &opts, auth);
                while let Some(ev) = inner.next().await {
                    if !matches!(ev, Event::Start) {
                        run.send(ev);
                    }
                }
                return;
            }
            for (k, v) in request_headers(&run.model, &ctx, &opts) {
                auth.headers.insert(k, v);
            }
            let ctx = shape_context(ctx, &auth);
            wire::stream(&mut run, &compat, &ctx, &opts, &auth).await;
        })
    }
}

/// Appends `opts.tail_reminder` as a last user message of the request's own copy of the context.
/// The Anthropic wire puts its message cache breakpoint on the message before it.
fn with_tail_reminder(mut ctx: Context, opts: &StreamOptions) -> Context {
    if let Some(text) = opts.tail_reminder.as_ref().filter(|t| !t.trim().is_empty()) {
        ctx.messages.push(crate::Message::User {
            content: vec![Content::Text { text: text.clone() }],
            timestamp: 0,
        });
    }
    ctx
}

/// Applies credential-specific shaping (Claude OAuth system prefix and tool-name prefix) to a copy of the context.
/// The wire layer strips the tool prefix from returned calls.
fn shape_context(mut ctx: Context, auth: &ResolvedAuth) -> Context {
    if let Some(prefix) = &auth.system_prefix {
        ctx.system.insert(
            0,
            SystemBlock {
                text: prefix.clone(),
                cache: None,
            },
        );
    }
    if let Some(prefix) = &auth.tool_prefix {
        for tool in &mut ctx.tools {
            tool.name = format!("{prefix}{}", tool.name);
        }
        for msg in &mut ctx.messages {
            match msg {
                crate::Message::Assistant { content, .. } => {
                    for c in content {
                        if let Content::ToolCall { name, .. } = c {
                            *name = format!("{prefix}{name}");
                        }
                    }
                }
                crate::Message::ToolResult { tool_name, .. } => {
                    *tool_name = format!("{prefix}{tool_name}")
                }
                crate::Message::User { .. } => {}
            }
        }
    }
    ctx
}
