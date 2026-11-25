//! OWNER: CoreIssues. One issue run: worktree, coding agent, checks, reviewer agent, commit, PR.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use futures::future::BoxFuture;
use router::{Content, Context, Message, Model, StopReason, StreamOptions, SystemBlock, ToolDef};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::{self, Attribution, LoopParams, Tool, ToolCx, ToolOutput};
use crate::issues::{self, Issue};
use crate::memory::{self, Scope};
use crate::projects::{self, Project};
use crate::{
    Core, CoreEvent, Notification, NotificationKind, bots, github, notify, now_ms, thread, tools,
};

const WORKER_MAX_STEPS: usize = 80;
const REVIEW_MAX_STEPS: usize = 30;
/// Test/lint failure rounds fed back to the agent before the attempt fails.
const MAX_CHECK_ROUNDS: usize = 3;
/// Reviewer change requests before the issue goes to the human with the open feedback.
const MAX_REVIEW_ROUNDS: usize = 2;
const CHECK_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const CHECK_OUTPUT_CHARS: usize = 8_000;
const DIFF_CHARS: usize = 100_000;

// ---------- process helpers ----------

/// `git -C dir args`; stdout untrimmed. Errors carry stderr.
pub(crate) fn git_raw(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `git -C dir args`; stdout trimmed.
pub(crate) fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    Ok(git_raw(dir, args)?.trim().to_string())
}

/// Runs `program args` in `dir` without blocking the runtime; stdout on success.
pub(crate) async fn cmd(dir: &Path, program: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .kill_on_drop(true)
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "{program} {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    &s[i..]
}

fn head(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

// ---------- worktrees ----------

/// Branch for a new attempt. Earlier releases used the misspelled `herness/` prefix; those branches
/// stay recorded in `issues.branch`, so resumes, diffs and merges keep finding them.
pub fn branch_name(issue_id: i64) -> String {
    format!("harness/issue-{issue_id}")
}

pub fn worktree_path(core: &Core, project_id: i64, issue_id: i64) -> PathBuf {
    core.data_dir
        .join("worktrees")
        .join(project_id.to_string())
        .join(issue_id.to_string())
}

/// Best effort: drops the issue's worktree (its branch stays).
pub(crate) fn remove_worktree(project: &Project, issue: &Issue) {
    let Some(wt) = &issue.worktree else { return };
    let repo = Path::new(&project.path);
    let _ = git(repo, &["worktree", "remove", "--force", wt]);
    let _ = std::fs::remove_dir_all(wt);
    let _ = git(repo, &["worktree", "prune"]);
}

/// Fresh attempt: a new worktree on a branch reset to the default branch.
fn fresh_worktree(project: &Project, wt: &Path, branch: &str) -> anyhow::Result<()> {
    let repo = Path::new(&project.path);
    let wt_s = wt.to_string_lossy();
    if wt.exists() {
        let _ = git(repo, &["worktree", "remove", "--force", &wt_s]);
        let _ = std::fs::remove_dir_all(wt);
    }
    git(repo, &["worktree", "prune"])?;
    let _ = git(repo, &["branch", "-D", branch]);
    std::fs::create_dir_all(wt.parent().unwrap())?;
    git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            branch,
            &wt_s,
            &project.default_branch,
        ],
    )?;
    Ok(())
}

/// Resumed run: reuse the worktree, recreating it from the branch if it vanished.
fn ensure_worktree(project: &Project, wt: &Path, branch: &str) -> anyhow::Result<()> {
    if wt.is_dir() {
        return Ok(());
    }
    let repo = Path::new(&project.path);
    git(repo, &["worktree", "prune"])?;
    std::fs::create_dir_all(wt.parent().unwrap())?;
    git(repo, &["worktree", "add", &wt.to_string_lossy(), branch])?;
    Ok(())
}

// ---------- control tools ----------

#[derive(Clone, Debug, PartialEq)]
enum Signal {
    Finish(String),
    Ask(String),
    Approve(String),
    RequestChanges(String),
}

/// A tool that records a signal and ends the agent loop (via the per-run child cancel token).
struct SignalTool {
    name: &'static str,
    description: &'static str,
    field: &'static str,
    make: fn(String) -> Signal,
    slot: Arc<Mutex<Option<Signal>>>,
}

impl Tool for SignalTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.name.into(),
            description: self.description.into(),
            parameters: json!({
                "type": "object",
                "properties": { self.field: { "type": "string" } },
                "required": [self.field],
            }),
        }
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolCx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let text = args
                .get(self.field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if text.is_empty() {
                return ToolOutput {
                    content: vec![Content::Text {
                        text: format!("`{}` is required", self.field),
                    }],
                    is_error: true,
                };
            }
            *self.slot.lock().unwrap() = Some((self.make)(text));
            cx.cancel.cancel();
            ToolOutput {
                content: vec![Content::Text {
                    text: "Recorded.".into(),
                }],
                is_error: false,
            }
        })
    }
}

fn signal_tool(
    name: &'static str,
    description: &'static str,
    field: &'static str,
    make: fn(String) -> Signal,
    slot: &Arc<Mutex<Option<Signal>>>,
) -> Arc<dyn Tool> {
    Arc::new(SignalTool {
        name,
        description,
        field,
        make,
        slot: slot.clone(),
    })
}

// ---------- prompts ----------

fn issue_text(issue: &Issue) -> String {
    let mut s = format!(
        "# Issue #{}: {}\n\n{}\n",
        issue.id,
        issue.title,
        issue.body.trim()
    );
    if !issue.acceptance.trim().is_empty() {
        s.push_str(&format!(
            "\n## Acceptance criteria\n\n{}\n",
            issue.acceptance.trim()
        ));
    }
    if !issue.labels.is_empty() {
        s.push_str(&format!("\nLabels: {}\n", issue.labels.join(", ")));
    }
    s
}

fn worker_system(
    core: &Core,
    project: &Project,
    issue: &Issue,
    wt: &Path,
) -> anyhow::Result<Vec<SystemBlock>> {
    let mut checks = String::new();
    if let Some(t) = &project.test_cmd {
        checks.push_str(&format!("- Tests: `{t}`\n"));
    }
    if let Some(l) = &project.lint_cmd {
        checks.push_str(&format!("- Lint: `{l}`\n"));
    }
    let base = format!(
        "You are a software engineer working on project \"{}\" in a git worktree at {} (branch {}, based on {}).\n\
         Implement the issue below with minimal, correct changes. Do not commit; the harness commits for you.\n\
         When the work is complete, call `finish` with a short summary of what changed.\n\
         If you are blocked on a decision only the user can make, call `ask_user` with one concrete question.\n\
         After `finish`, the project's checks run and a reviewer inspects the diff; their feedback comes back to you.\n{}",
        project.name,
        wt.display(),
        issue
            .branch
            .clone()
            .unwrap_or_else(|| branch_name(issue.id)),
        project.default_branch,
        if checks.is_empty() {
            String::new()
        } else {
            format!("\nChecks:\n{checks}")
        },
    );
    let mut blocks = vec![
        SystemBlock {
            text: base,
            cache: None,
        },
        SystemBlock {
            text: issue_text(issue),
            cache: None,
        },
    ];
    let mem = memory::render_for_prompt(core, Scope::Project(project.id))?;
    if !mem.trim().is_empty() {
        blocks.push(SystemBlock {
            text: format!("# Project memory\n\n{mem}"),
            cache: None,
        });
    }
    blocks.last_mut().unwrap().cache = Some(router::CacheTtl::Short);
    Ok(blocks)
}

fn first_user_message(core: &Core, issue: &Issue) -> anyhow::Result<Message> {
    let mut text = String::from("Start working on the issue.");
    let comments = issues::comments(core, issue.id)?;
    if !comments.is_empty() {
        text.push_str("\n\nIssue comments so far:\n");
        for c in comments {
            text.push_str(&format!("\n[{}] {}\n", c.author, c.body));
        }
    }
    Ok(user_msg(text))
}

fn user_msg(text: String) -> Message {
    Message::User {
        content: vec![Content::Text { text }],
        timestamp: now_ms(),
    }
}

fn push_user(core: &Core, thread_id: i64, ctx: &mut Context, text: String) -> anyhow::Result<()> {
    let msg = user_msg(text);
    thread::append_message(core, thread_id, &msg)?;
    ctx.messages.push(msg);
    Ok(())
}

fn last_assistant_text(ctx: &Context) -> String {
    ctx.messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|c| {
                        if let Content::Text { text } = c {
                            Some(text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn last_error(ctx: &Context) -> String {
    ctx.messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant { error, .. } => error.clone(),
            _ => None,
        })
        .unwrap_or_default()
}

// ---------- model ----------

/// Attempt 1 (and resumed runs) use the primary model; attempt N>=2 uses `fallback_models[N-2]` if set.
/// The primary model is the project's `worker_model`, else the lead bot's model (its `default` role).
fn pick_model(core: &Core, project: &Project, attempt: i64) -> anyhow::Result<String> {
    if attempt >= 2 {
        let fallbacks: Vec<String> = core.db.setting("fallback_models")?.unwrap_or_default();
        if let Some(m) = fallbacks.get((attempt - 2) as usize) {
            return Ok(m.clone());
        }
    }
    if let Some(m) = &project.worker_model {
        return Ok(m.clone());
    }
    let Some(bot_id) = project.bot_id else {
        bail!("project {} has no worker model and no lead bot", project.id)
    };
    core.db.with(|c| {
        Ok(
            c.query_row("SELECT model FROM bots WHERE id = ?1", [bot_id], |r| {
                r.get(0)
            })?,
        )
    })
}

// ---------- run ----------

enum Outcome {
    Review {
        summary: String,
        reviewer_note: Option<String>,
    },
    NeedsInput(String),
    Cancelled,
}

struct Run {
    core: Arc<Core>,
    project: Project,
    issue: Issue,
    model: Model,
    /// The lead bot's `default` role effort (workers act for the lead bot); None without a lead bot.
    effort: Option<router::Effort>,
    wt: PathBuf,
    branch: String,
    cancel: CancellationToken,
    attribution: Attribution,
}

impl Run {
    fn params(
        &self,
        kind: &str,
        thread_id: i64,
        tools: &[Arc<dyn Tool>],
        max_steps: usize,
    ) -> LoopParams {
        // Child token: control tools cancel it to end this loop without cancelling the whole run.
        let cancel = self.cancel.child_token();
        LoopParams {
            llm: self.core.llm.clone(),
            model: self.model.clone(),
            tools: tools.to_vec(),
            opts: StreamOptions {
                session_id: Some(format!("issue-{}-{kind}", self.issue.id)),
                cancel: Some(cancel.clone()),
                reasoning: self.effort,
                ..Default::default()
            },
            max_steps,
            tool_cx: ToolCx {
                thread_id,
                cwd: self.wt.clone(),
                cancel,
                spill_dir: None,
                web: None,
            },
            attribution: Attribution {
                thread_kind: kind.into(),
                ..self.attribution.clone()
            },
        }
    }
}

/// Runs one issue that the scheduler moved to `running`, and moves it on to needs_input, review,
/// queued (retry) or failed. Returns Err only when the issue state itself could not be updated.
pub async fn run_issue(core: Arc<Core>, issue_id: i64) -> anyhow::Result<()> {
    let cancel = CancellationToken::new();
    let watcher = {
        let mut rx = core.events.subscribe();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let CoreEvent::IssueChanged {
                    issue_id: id,
                    state,
                    ..
                } = ev
                    && id == issue_id
                    && state == "cancelled"
                {
                    cancel.cancel();
                    break;
                }
            }
        })
    };
    let started = Instant::now();
    let result = attempt(&core, issue_id, &cancel).await;
    watcher.abort();

    let cost: f64 = core.db.with(|c| {
        let cost = c.query_row(
            "SELECT COALESCE(SUM(cost_total), 0) FROM requests WHERE issue_id = ?1",
            [issue_id],
            |r| r.get(0),
        )?;
        c.execute(
            "UPDATE issues SET cost_usd = ?2 WHERE id = ?1",
            (issue_id, cost),
        )?;
        Ok(cost)
    })?;
    let issue = issues::get(&core, issue_id)?;
    let project = projects::get(&core, issue.project_id)?;
    let link = Some(format!("harness://issue/{issue_id}"));
    let duration = fmt_duration(started.elapsed());

    match result {
        _ if cancel.is_cancelled() || issue.state == "cancelled" => {
            remove_worktree(&project, &issue);
        }
        Ok(Outcome::Cancelled) => {}
        Ok(Outcome::NeedsInput(question)) => {
            issues::add_comment(&core, issue_id, "agent", &question)?;
            github::mirror_comment(&core, issue_id, &question).await;
            if issues::transition(&core, issue_id, Some("running"), "needs_input")? {
                send(
                    &core,
                    NotificationKind::NeedsInput,
                    format!("Question on #{issue_id}: {}", issue.title),
                    head(&question, 500).into(),
                    link,
                    &issue,
                    &project,
                )
                .await;
            }
        }
        Ok(Outcome::Review {
            summary,
            reviewer_note,
        }) => {
            let files = changed_files(&project, &issue).unwrap_or_default();
            let mut comment = format!("Ready for review.\n\n{summary}");
            if let Some(note) = &reviewer_note {
                comment.push_str(&format!("\n\nReviewer still requests changes:\n{note}"));
            }
            if let Some(pr) = &issue.pr_url {
                comment.push_str(&format!("\n\nPR: {pr}"));
            }
            issues::add_comment(&core, issue_id, "agent", &comment)?;
            github::mirror_comment(&core, issue_id, &comment).await;
            if issues::transition(&core, issue_id, Some("running"), "review")? {
                let body = format!(
                    "{}\nCost ${cost:.2} · {duration} · {} file{} changed",
                    summary.lines().take(3).collect::<Vec<_>>().join("\n"),
                    files.len(),
                    if files.len() == 1 { "" } else { "s" }
                );
                send(
                    &core,
                    NotificationKind::ReviewReady,
                    format!("Review ready #{issue_id}: {}", issue.title),
                    body,
                    link,
                    &issue,
                    &project,
                )
                .await;
                report(
                    &core,
                    &project,
                    &issue,
                    &format!(
                        "ready for review ({} files, ${cost:.2}). {summary}",
                        files.len()
                    ),
                );
            }
        }
        Err(e) => {
            let reason = format!("{e:#}");
            tracing::warn!(
                "issue {issue_id} attempt {} failed: {reason}",
                issue.attempts
            );
            issues::add_comment(
                &core,
                issue_id,
                "agent",
                &format!("Attempt {} failed: {reason}", issue.attempts),
            )?;
            if issue.attempts < issue.max_attempts {
                core.db.with(|c| {
                    c.execute(
                        "UPDATE issues SET resume_thread = NULL WHERE id = ?1",
                        [issue_id],
                    )?;
                    Ok(())
                })?;
                issues::transition(&core, issue_id, Some("running"), "queued")?;
            } else if issues::transition(&core, issue_id, Some("running"), "failed")? {
                let body = format!(
                    "{}\nCost ${cost:.2} · {} attempts",
                    head(&reason, 400),
                    issue.attempts
                );
                send(
                    &core,
                    NotificationKind::IssueFailed,
                    format!("Failed #{issue_id}: {}", issue.title),
                    body,
                    link,
                    &issue,
                    &project,
                )
                .await;
                report(
                    &core,
                    &project,
                    &issue,
                    &format!(
                        "failed after {} attempts: {}",
                        issue.attempts,
                        head(&reason, 300)
                    ),
                );
            }
        }
    }
    Ok(())
}

async fn send(
    core: &Core,
    kind: NotificationKind,
    title: String,
    body: String,
    link: Option<String>,
    issue: &Issue,
    project: &Project,
) {
    let n = Notification {
        kind,
        title,
        body,
        link,
        issue_id: Some(issue.id),
        bot_id: project.bot_id,
    };
    if let Err(e) = notify::send(core, n).await {
        tracing::warn!("notify: {e:#}");
    }
}

/// Short report to the lead bot plus an indexed project memory.
fn report(core: &Arc<Core>, project: &Project, issue: &Issue, what: &str) {
    let text = format!(
        "Issue #{} \"{}\": {}",
        issue.id,
        issue.title,
        head(what, 600)
    );
    if let Err(e) = memory::add(
        core,
        Scope::Project(project.id),
        &memory::NewMemory::new("indexed", &text, &format!("worker:issue:{}", issue.id)),
    ) {
        tracing::warn!("project log memory: {e:#}");
    }
    if let Some(bot_id) = project.bot_id
        && let Err(e) = bots::enqueue_system_input(core, bot_id, text)
    {
        tracing::warn!("lead bot report: {e:#}");
    }
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn changed_files(project: &Project, issue: &Issue) -> anyhow::Result<Vec<String>> {
    let branch = issue.branch.as_deref().context("no branch")?;
    let out = git(
        Path::new(&project.path),
        &[
            "diff",
            "--name-only",
            &format!("{}...{branch}", project.default_branch),
        ],
    )?;
    Ok(out.lines().map(str::to_string).collect())
}

async fn attempt(
    core: &Arc<Core>,
    issue_id: i64,
    cancel: &CancellationToken,
) -> anyhow::Result<Outcome> {
    let issue = issues::get(core, issue_id)?;
    if issue.state != "running" {
        // Cancelled between scheduling and the watcher subscribing.
        return Ok(Outcome::Cancelled);
    }
    let project = projects::get(core, issue.project_id)?;
    let wt = worktree_path(core, project.id, issue_id);
    let resume = issue.resume_thread;
    let branch = match (resume, &issue.branch) {
        // A resumed run continues on its recorded branch, whatever its prefix.
        (Some(_), Some(b)) => b.clone(),
        _ => branch_name(issue_id),
    };

    let model_ref = match resume {
        Some(_) => {
            ensure_worktree(&project, &wt, &branch)?;
            match &issue.model {
                Some(m) => m.clone(),
                None => pick_model(core, &project, issue.attempts.max(1))?,
            }
        }
        None => {
            // Count the attempt first so a misconfiguration fails the issue instead of retrying forever.
            let attempts = issue.attempts + 1;
            core.db.with(|c| {
                c.execute(
                    "UPDATE issues SET attempts = ?2, branch = ?3, worktree = ?4 WHERE id = ?1",
                    rusqlite::params![issue_id, attempts, branch, wt.to_string_lossy()],
                )?;
                Ok(())
            })?;
            let m = pick_model(core, &project, attempts)?;
            core.db.with(|c| {
                c.execute("UPDATE issues SET model = ?2 WHERE id = ?1", (issue_id, &m))?;
                Ok(())
            })?;
            fresh_worktree(&project, &wt, &branch)?;
            // A fresh attempt resets the branch anyway; drop the old-prefix one it replaces.
            if let Some(old) = issue.branch.as_ref().filter(|b| **b != branch) {
                let _ = git(Path::new(&project.path), &["branch", "-D", old]);
            }
            m
        }
    };
    core.db.with(|c| {
        c.execute(
            "UPDATE issues SET resume_thread = NULL WHERE id = ?1",
            [issue_id],
        )?;
        Ok(())
    })?;
    let model = core
        .catalog
        .get(&model_ref)
        .with_context(|| format!("unknown model {model_ref}"))?;
    let issue = issues::get(core, issue_id)?;

    let slot: Arc<Mutex<Option<Signal>>> = Arc::default();
    let mut tool_list = tools::coding_tools();
    tool_list.push(signal_tool(
        "finish",
        "Call when the issue is fully implemented. `summary`: what changed and why, a few lines.",
        "summary",
        Signal::Finish,
        &slot,
    ));
    tool_list.push(signal_tool(
        "ask_user",
        "Ask the user one concrete question when blocked on a decision only they can make. Ends your turn; their answer arrives as the next message.",
        "question",
        Signal::Ask,
        &slot,
    ));
    let defs = agent::tool_defs(&tool_list);

    let system = worker_system(core, &project, &issue, &wt)?;
    let (thread_id, mut ctx) = match resume {
        Some(t) => {
            let (summary, mut messages) = thread::load_live(core, t)?;
            if let Some(s) = summary {
                messages.insert(
                    0,
                    user_msg(format!("Summary of the earlier conversation:\n{s}")),
                );
            }
            (
                t,
                Context {
                    system,
                    messages,
                    tools: defs,
                },
            )
        }
        None => {
            let t = thread::create(core, "worker", project.bot_id, Some(issue_id))?;
            let mut ctx = Context {
                system,
                messages: Vec::new(),
                tools: defs,
            };
            let first = first_user_message(core, &issue)?;
            thread::append_message(core, t, &first)?;
            ctx.messages.push(first);
            (t, ctx)
        }
    };

    let effort = match project.bot_id {
        Some(b) => crate::bots::get(core, b)
            .ok()
            .and_then(|b| crate::roles::default_effort(&b)),
        None => None,
    };
    let run = Run {
        core: core.clone(),
        effort,
        attribution: Attribution {
            thread_kind: "worker".into(),
            bot_id: project.bot_id,
            project_id: Some(project.id),
            issue_id: Some(issue_id),
        },
        project,
        issue,
        model,
        wt,
        branch,
        cancel: cancel.clone(),
    };

    let mut check_rounds = 0;
    let mut review_rounds = 0;
    loop {
        *slot.lock().unwrap() = None;
        let stop = agent::run(
            core,
            thread_id,
            &mut ctx,
            &run.params("worker", thread_id, &tool_list, WORKER_MAX_STEPS),
        )
        .await?;
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let signal = slot.lock().unwrap().take();
        let summary = match signal {
            Some(Signal::Ask(q)) => {
                park(core, issue_id, thread_id)?;
                return Ok(Outcome::NeedsInput(q));
            }
            Some(Signal::Finish(s)) => s,
            _ if stop == StopReason::Stop && !last_assistant_text(&ctx).is_empty() => {
                last_assistant_text(&ctx)
            }
            _ => bail!(
                "worker agent stopped ({stop:?}) without finishing {}",
                last_error(&ctx)
            ),
        };

        if let Some(failure) = run_checks(&run).await? {
            check_rounds += 1;
            if check_rounds > MAX_CHECK_ROUNDS {
                bail!(
                    "checks still failing after {MAX_CHECK_ROUNDS} fix rounds:\n{}",
                    head(&failure, 1500)
                );
            }
            push_user(
                core,
                thread_id,
                &mut ctx,
                format!("Checks failed. Fix the problems, then call `finish` again.\n\n{failure}"),
            )?;
            continue;
        }

        let verdict = review(&run, &summary).await?;
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let reviewer_note = match verdict {
            Signal::RequestChanges(feedback) if review_rounds < MAX_REVIEW_ROUNDS => {
                review_rounds += 1;
                push_user(
                    core,
                    thread_id,
                    &mut ctx,
                    format!(
                        "A reviewer requested changes. Address them, then call `finish` again.\n\n{feedback}"
                    ),
                )?;
                continue;
            }
            Signal::RequestChanges(feedback) => Some(feedback),
            _ => None,
        };

        commit(&run, &summary)?;
        let pr = github::push_and_open_pr(&run.project, &run.issue, &run.wt, &run.branch, &summary)
            .await;
        match pr {
            Ok(Some(url)) => core.db.with(|c| {
                c.execute(
                    "UPDATE issues SET pr_url = ?2 WHERE id = ?1",
                    (issue_id, url),
                )?;
                Ok(())
            })?,
            Ok(None) => {}
            Err(e) => {
                issues::add_comment(
                    core,
                    issue_id,
                    "agent",
                    &format!("Opening the PR failed: {e:#}"),
                )?;
            }
        }
        park(core, issue_id, thread_id)?;
        return Ok(Outcome::Review {
            summary,
            reviewer_note,
        });
    }
}

/// The next run (after an answer or a change request) continues this thread.
fn park(core: &Core, issue_id: i64, thread_id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "UPDATE issues SET resume_thread = ?2 WHERE id = ?1",
            (issue_id, thread_id),
        )?;
        Ok(())
    })
}

/// Runs test_cmd then lint_cmd in the worktree. Some(report) on the first failure.
async fn run_checks(run: &Run) -> anyhow::Result<Option<String>> {
    for c in [&run.project.test_cmd, &run.project.lint_cmd]
        .into_iter()
        .flatten()
    {
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(c)
            .current_dir(&run.wt)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::select! {
            out = tokio::time::timeout(CHECK_TIMEOUT, child) => out,
            _ = run.cancel.cancelled() => return Ok(None),
        };
        let report = match out {
            Err(_) => format!(
                "`{c}` timed out after {} minutes.",
                CHECK_TIMEOUT.as_secs() / 60
            ),
            Ok(out) => {
                let out = out?;
                if out.status.success() {
                    continue;
                }
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                format!(
                    "`{c}` failed ({}):\n```\n{}\n```",
                    out.status,
                    tail(&text, CHECK_OUTPUT_CHARS)
                )
            }
        };
        return Ok(Some(report));
    }
    Ok(None)
}

/// Reviewer agent on a fresh `review` thread: read-only tools + the staged diff. Returns Approve or RequestChanges.
async fn review(run: &Run, summary: &str) -> anyhow::Result<Signal> {
    let core = &run.core;
    git(&run.wt, &["add", "-A"])?;
    let base = git(
        &run.wt,
        &["merge-base", &run.project.default_branch, "HEAD"],
    )?;
    let diff = git_raw(&run.wt, &["diff", "--cached", &base])?;
    let mut diff_text = head(&diff, DIFF_CHARS).to_string();
    if diff.len() > DIFF_CHARS {
        diff_text.push_str("\n[diff truncated; read files for the rest]");
    }

    let slot: Arc<Mutex<Option<Signal>>> = Arc::default();
    let mut tool_list = tools::read_only_tools();
    tool_list.push(signal_tool(
        "approve",
        "Approve the change. `notes`: optional remarks.",
        "notes",
        Signal::Approve,
        &slot,
    ));
    tool_list.push(signal_tool(
        "request_changes",
        "Request changes. `feedback`: concrete, actionable problems to fix.",
        "feedback",
        Signal::RequestChanges,
        &slot,
    ));
    let defs = agent::tool_defs(&tool_list);
    let system = vec![
        SystemBlock {
            text: format!(
                "You review a change made by another agent for project \"{}\". The worktree is {}.\n\
                 Check that the diff implements the issue and meets the acceptance criteria, and look for bugs.\n\
                 Use the read-only tools if you need more context. End by calling `approve` or `request_changes`.\n\
                 Only request changes for real problems, not style preferences.",
                run.project.name,
                run.wt.display()
            ),
            cache: None,
        },
        SystemBlock {
            text: issue_text(&run.issue),
            cache: Some(router::CacheTtl::Short),
        },
    ];
    let thread_id = thread::create(core, "review", run.project.bot_id, Some(run.issue.id))?;
    let mut ctx = Context {
        system,
        messages: Vec::new(),
        tools: defs,
    };
    push_user(
        core,
        thread_id,
        &mut ctx,
        format!(
            "Author's summary:\n{summary}\n\nDiff against {}:\n```diff\n{diff_text}\n```",
            run.project.default_branch
        ),
    )?;
    let stop = agent::run(
        core,
        thread_id,
        &mut ctx,
        &run.params("review", thread_id, &tool_list, REVIEW_MAX_STEPS),
    )
    .await?;
    let signal = slot.lock().unwrap().take();
    match signal {
        Some(s) => Ok(s),
        None if run.cancel.is_cancelled() => Ok(Signal::Approve(String::new())),
        // A reviewer that answers in prose without a verdict is treated as approving.
        None if stop == StopReason::Stop => Ok(Signal::Approve(last_assistant_text(&ctx))),
        None => bail!(
            "reviewer stopped ({stop:?}) without a verdict {}",
            last_error(&ctx)
        ),
    }
}

/// Commits everything in the worktree (no-op when nothing changed).
fn commit(run: &Run, summary: &str) -> anyhow::Result<()> {
    git(&run.wt, &["add", "-A"])?;
    if git(&run.wt, &["status", "--porcelain"])?.is_empty() {
        return Ok(());
    }
    let title = format!("{} (#{})", run.issue.title, run.issue.id);
    let mut args: Vec<&str> = Vec::new();
    // Fall back to a harness identity only when the repo has none configured.
    if git(&run.wt, &["config", "user.email"]).is_err() {
        args.extend([
            "-c",
            "user.name=harness",
            "-c",
            "user.email=harness@localhost",
        ]);
    }
    args.extend(["commit", "-q", "-m", &title, "-m", summary]);
    git(&run.wt, &args)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use router::ScriptedLlm;

    use super::*;
    use crate::issues::{IssueInput, create, queue, transition};
    use crate::projects::tests::{core_with, temp_repo, test_project};

    fn start(core: &Core, project_id: i64) -> i64 {
        let i = create(
            core,
            &IssueInput {
                project_id,
                title: "Add hello".into(),
                body: "Create hello.txt".into(),
                ..Default::default()
            },
        )
        .unwrap();
        queue(core, i.id).unwrap();
        assert!(transition(core, i.id, Some("queued"), "running").unwrap());
        i.id
    }

    #[tokio::test]
    async fn worker_commits_and_moves_to_review() {
        let llm = Arc::new(ScriptedLlm::new([
            ScriptedLlm::tool_call(
                "c1",
                "write",
                json!({"path": "hello.txt", "content": "hello\n"}),
            ),
            ScriptedLlm::tool_call("c2", "finish", json!({"summary": "Added hello.txt"})),
            ScriptedLlm::tool_call("r1", "approve", json!({"notes": "LGTM"})),
        ]));
        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(llm.clone(), tmp.path());
        let p = test_project(&core, repo.path());
        let id = start(&core, p.id);

        run_issue(core.clone(), id).await.unwrap();

        let issue = issues::get(&core, id).unwrap();
        assert_eq!(issue.state, "review");
        assert_eq!(issue.attempts, 1);
        let branch = branch_name(id);
        let files = git(
            repo.path(),
            &["diff", "--name-only", &format!("main...{branch}")],
        )
        .unwrap();
        assert_eq!(files, "hello.txt");
        let msg = git(repo.path(), &["log", "-1", "--format=%s", &branch]).unwrap();
        assert_eq!(msg, format!("Add hello (#{id})"));
        // Reviewer saw the diff.
        let review_json =
            serde_json::to_string(&llm.seen.lock().unwrap().last().unwrap().messages).unwrap();
        assert!(review_json.contains("+hello"));

        // Approve merges into main.
        issues::approve(&core, id).await.unwrap();
        assert_eq!(issues::get(&core, id).unwrap().state, "done");
        assert!(repo.path().join("hello.txt").exists());
    }

    #[tokio::test]
    async fn ask_user_parks_and_answer_resumes_same_thread() {
        let llm = Arc::new(ScriptedLlm::new([
            ScriptedLlm::tool_call("c1", "ask_user", json!({"question": "Which greeting?"})),
            ScriptedLlm::tool_call("c2", "finish", json!({"summary": "Used hi"})),
            ScriptedLlm::tool_call("r1", "approve", json!({"notes": "ok"})),
        ]));
        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(llm.clone(), tmp.path());
        let p = test_project(&core, repo.path());
        let id = start(&core, p.id);

        run_issue(core.clone(), id).await.unwrap();
        let issue = issues::get(&core, id).unwrap();
        assert_eq!(issue.state, "needs_input");
        let thread_id = issue.resume_thread.unwrap();
        let comments = issues::comments(&core, id).unwrap();
        assert_eq!(comments.last().unwrap().body, "Which greeting?");

        issues::answer(&core, id, "Say hi").await.unwrap();
        assert_eq!(issues::get(&core, id).unwrap().state, "queued");

        assert!(transition(&core, id, Some("queued"), "running").unwrap());
        run_issue(core.clone(), id).await.unwrap();
        let issue = issues::get(&core, id).unwrap();
        assert_eq!(issue.state, "review");
        assert_eq!(issue.attempts, 1);
        let workers: Vec<_> = issues::threads(&core, id)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind == "worker")
            .collect();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, thread_id);
        // The resumed request carried the answer after the question.
        let seen = llm.seen.lock().unwrap();
        assert!(
            serde_json::to_string(&seen[1].messages)
                .unwrap()
                .contains("Say hi")
        );
    }

    #[tokio::test]
    async fn resume_keeps_an_old_prefix_branch() {
        let llm = Arc::new(ScriptedLlm::new([
            ScriptedLlm::tool_call("c1", "ask_user", json!({"question": "Which greeting?"})),
            ScriptedLlm::tool_call("c2", "write", json!({"path": "hi.txt", "content": "hi\n"})),
            ScriptedLlm::tool_call("c3", "finish", json!({"summary": "Used hi"})),
            ScriptedLlm::tool_call("r1", "approve", json!({"notes": "ok"})),
        ]));
        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(llm, tmp.path());
        let p = test_project(&core, repo.path());
        let id = start(&core, p.id);
        run_issue(core.clone(), id).await.unwrap();
        // Parked by a build that still used the misspelled prefix.
        let old = format!("herness/issue-{id}");
        let wt = worktree_path(&core, p.id, id);
        git(&wt, &["branch", "-m", &old]).unwrap();
        core.db
            .with(|c| {
                c.execute("UPDATE issues SET branch = ?2 WHERE id = ?1", (id, &old))?;
                Ok(())
            })
            .unwrap();

        issues::answer(&core, id, "Say hi").await.unwrap();
        assert!(transition(&core, id, Some("queued"), "running").unwrap());
        run_issue(core.clone(), id).await.unwrap();
        let issue = issues::get(&core, id).unwrap();
        assert_eq!(issue.state, "review");
        assert_eq!(issue.branch.as_deref(), Some(old.as_str()));
        let msg = git(repo.path(), &["log", "-1", "--format=%s", &old]).unwrap();
        assert_eq!(msg, format!("Add hello (#{id})"));
        assert!(
            git(
                repo.path(),
                &["rev-parse", "--verify", "-q", &branch_name(id)]
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn failing_checks_exhaust_attempts() {
        let mut turns = Vec::new();
        for _ in 0..=MAX_CHECK_ROUNDS {
            turns.push(ScriptedLlm::tool_call(
                "c",
                "finish",
                json!({"summary": "done"}),
            ));
        }
        let llm = Arc::new(ScriptedLlm::new(turns));
        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(llm, tmp.path());
        let p = test_project(&core, repo.path());
        projects::update(
            &core,
            &Project {
                test_cmd: Some("echo boom; exit 1".into()),
                ..p.clone()
            },
        )
        .unwrap();
        let id = start(&core, p.id);
        core.db
            .with(|c| {
                c.execute("UPDATE issues SET max_attempts = 1 WHERE id = ?1", [id])?;
                Ok(())
            })
            .unwrap();
        run_issue(core.clone(), id).await.unwrap();
        let issue = issues::get(&core, id).unwrap();
        assert_eq!(issue.state, "failed");
        assert!(
            issues::comments(&core, id)
                .unwrap()
                .last()
                .unwrap()
                .body
                .contains("boom")
        );
    }
}
