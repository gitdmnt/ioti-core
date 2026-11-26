use futures::stream;
use router::{Event, EventStream, RequestMetrics, ScriptedLlm, Usage};

use super::*;
use crate::agent::testutil::{self, eventually};
use crate::bots::BotInput;
use crate::tasks::{self, TaskInput};

const NOOP: &str = r#"{"ops":[]}"#;

fn new_bot(core: &Core) -> Bot {
    bots::create(
        core,
        &BotInput {
            name: "Ann".into(),
            model: "test/m".into(),
            ..Default::default()
        },
    )
    .unwrap()
}

fn new_task(core: &Arc<Core>, bot: &Bot) -> Task {
    let input = TaskInput::brief("Deploy", "rotate the deploy keys");
    tasks::create(core, bot.id, &input).unwrap()
}

/// The report step's `task_report` with two lessons: enough to send a task that was not hard to review (6.3).
fn learned() -> Vec<Content> {
    ScriptedLlm::tool_call(
        "report",
        "task_report",
        json!({"outcome": "rotated", "decisions": [],
            "learned": ["the key server wants the old key last", "restart the agent after the swap"]}),
    )
}

fn create_skill() -> Vec<Content> {
    ScriptedLlm::tool_call(
        "s1",
        "skill_manage",
        json!({"action": "create", "name": "deploy-key-rotation",
            "description": "Rotating deploy keys: the order the key server wants",
            "body": "Steps: new key first, the old key last, then restart the agent."}),
    )
}

/// The quota window `test`/`weekly` (the test model's provider) at `used`.
fn quota(core: &Core, used: f64) {
    stats::record_quota(
        core,
        &[router::quota::QuotaWindow {
            provider: "test".into(),
            window: "weekly".into(),
            used_fraction: used,
            resets_at: Some(now_ms() + 86_400_000),
            limited: false,
        }],
    )
    .unwrap();
}

fn count(core: &Core, sql: &str) -> i64 {
    core.db
        .with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .unwrap()
}

/// (method, result) of every review that got past the gate.
fn reviews(core: &Core) -> Vec<(String, Option<String>)> {
    core.db
        .with(|c| {
            let mut st = c.prepare("SELECT method, result FROM skill_reviews ORDER BY id")?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .unwrap()
}

/// `review` of every ended turn of the task.
fn sent_to_review(core: &Core, task: i64) -> Vec<Option<bool>> {
    core.db
        .with(|c| {
            let mut st =
                c.prepare("SELECT review FROM task_turns WHERE task_id = ?1 ORDER BY id")?;
            let rows = st
                .query_map([task], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .unwrap()
}

fn texts(ctx: &Context) -> Vec<String> {
    ctx.messages.iter().map(thread::plain_text).collect()
}

#[test]
fn the_gate_picks_the_method() {
    use Method::*;
    let warm = 60_000;
    let cold = WARM_MS + 1;
    // (mode, since the last request, left for the task's model, left for smol) → method
    let cases = [
        ((Mode::Auto, warm, 1.0, 1.0), Some(Fork)),
        ((Mode::Auto, WARM_MS, 0.30, 1.0), Some(Fork)),
        ((Mode::Auto, cold, 1.0, 1.0), Some(Summary)),
        ((Mode::Auto, warm, 0.29, 0.29), Some(Summary)),
        ((Mode::Auto, warm, 0.15, 0.15), Some(Summary)),
        ((Mode::Auto, warm, 0.14, 0.14), None),
        // The summary's model is another provider's, with quota left.
        ((Mode::Auto, warm, 0.05, 0.9), Some(Summary)),
        ((Mode::Summary, warm, 1.0, 1.0), Some(Summary)),
        ((Mode::Summary, warm, 1.0, 0.1), None),
        ((Mode::Off, warm, 1.0, 1.0), None),
    ];
    for ((mode, since, task, smol), want) in cases {
        assert_eq!(
            choose(mode, since, task, smol),
            want,
            "{mode:?} {since} {task} {smol}"
        );
    }
    assert_eq!(
        serde_json::from_str::<Mode>(r#""summary""#).unwrap(),
        Mode::Summary
    );
}

/// 6.4: the fork sends the task's own context with one instruction more, writes through `Actor::Review`, is
/// refused every tool but its four, and leaves numbers only.
#[tokio::test(flavor = "multi_thread")]
async fn a_warm_review_forks_the_task_and_writes_a_managed_skill() {
    let (core, llm, dir) = testutil::core(
        vec![
            ScriptedLlm::text("Rotated."),
            learned(),
            ScriptedLlm::text("Reported."),
            // The review.
            create_skill(),
            ScriptedLlm::tool_call("s2", "bash", json!({"command": "touch made-by-review"})),
            ScriptedLlm::tool_call(
                "s3",
                "skill_manage",
                json!({"action": "patch", "name": "deploy-key-rotation", "old": "Steps", "new": "Order"}),
            ),
            ScriptedLlm::text("Wrote deploy-key-rotation."),
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
        ],
        200_000,
    );
    let bot = new_bot(&core);
    let t = new_task(&core, &bot);
    eventually(|| tasks::get(&core, t.id).unwrap().status == "done").await;
    assert_eq!(sent_to_review(&core, t.id), [Some(true)]);
    assert_eq!(reviews(&core), [("fork".into(), Some("done".into()))]);

    // The skill is under skills-managed/, for the bot (the task has no project).
    let file = skills::managed_dir(dir.path())
        .join(format!("bot-{}", bot.id))
        .join("deploy-key-rotation/SKILL.md");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("the old key last"), "{text}");
    let skill = skills::find(
        &core,
        View {
            bot: Some(bot.id),
            project: None,
        },
        "deploy-key-rotation",
    )
    .unwrap();
    assert_eq!(
        (skill.kind, skill.created_task),
        (Kind::Managed, Some(t.id))
    );
    let events = skills::events(&core, skill.id).unwrap();
    assert_eq!(
        events.len(),
        1,
        "the patch was refused: the review had not read the skill"
    );
    let (actor, task): (String, Option<i64>) = core
        .db
        .with(|c| {
            Ok(c.query_row(
                "SELECT actor, task_id FROM skill_events WHERE skill_id = ?1 AND action = 'created'",
                [skill.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((actor.as_str(), task), ("review", Some(t.id)));

    {
        let seen = llm.seen.lock().unwrap();
        let opts = llm.seen_opts.lock().unwrap();
        // Request 3 is the review's first: the task's prompt, tools and conversation, one message more.
        let (task_last, review) = (&seen[2], &seen[3]);
        assert_eq!(review.system, task_last.system);
        assert_eq!(review.tools, task_last.tools);
        assert!(review.tools.iter().any(|d| d.name == "skill_manage"));
        let (before, now) = (texts(task_last), texts(review));
        assert_eq!(now[..before.len()], before[..]);
        assert_eq!(now[before.len()], "Reported.");
        assert_eq!(now.len(), before.len() + 2);
        assert!(now[now.len() - 1].contains("[skill review]"), "{now:?}");
        assert!(now[now.len() - 1].contains("(none yet)"), "{now:?}");
        // Same cache key, cache mark and effort as the task's requests.
        assert_eq!(opts[3].session_id, Some(format!("thread-{}", t.thread_id)));
        assert_eq!(opts[3].session_id, opts[2].session_id);
        assert_eq!(opts[3].message_cache, opts[2].message_cache);
        assert_eq!(opts[3].reasoning, opts[2].reasoning);
        // `bash` is in the list and refused when called; the unread skill is not patched.
        let last = texts(&seen[6]);
        assert!(
            last[last.len() - 3].contains("Not available during the skill review"),
            "{last:?}"
        );
        assert!(
            last[last.len() - 1].contains("with `skill` first"),
            "{last:?}"
        );
    }
    let workspace = dir.path().join("bots").join(bot.id.to_string());
    assert!(workspace.is_dir() && !workspace.join("made-by-review").exists());

    // The task's thread got nothing; the review's thread is empty and its requests are in stats as `skill`.
    let (_, live) = thread::load_live(&core, t.thread_id).unwrap();
    assert!(
        live.iter()
            .all(|m| !thread::plain_text(m).contains("[skill review]"))
    );
    assert_eq!(
        count(&core, "SELECT COUNT(*) FROM threads WHERE kind = 'skill'"),
        1
    );
    assert_eq!(
        count(
            &core,
            "SELECT COUNT(*) FROM events e JOIN threads t ON t.id = e.thread_id WHERE t.kind = 'skill'"
        ),
        0
    );
    assert_eq!(
        count(
            &core,
            "SELECT COUNT(*) FROM requests WHERE thread_kind = 'skill'"
        ),
        4
    );
    assert_eq!(
        count(
            &core,
            &format!(
                "SELECT COUNT(*) FROM requests WHERE thread_kind = 'skill' AND thread_id = {}",
                t.thread_id
            )
        ),
        0
    );
    let shown = skills::review_stats(&core, 30).unwrap();
    assert_eq!((shown.tasks_done, shown.reviews), (1, Some(1)));
    assert!(shown.cost_usd.is_some());
}

/// 6.5: under 30 % left the review reads a summary with the `smol` model; under 15 % there is none, and that
/// one does not count as the task's review (6.2), so the next turn is reviewed and the one after is not.
#[tokio::test(flavor = "multi_thread")]
async fn low_quota_reviews_from_a_summary_and_very_low_quota_not_at_all() {
    let (core, llm, _dir) = testutil::core(
        vec![
            // Turn 1 at 10 % left: no review.
            ScriptedLlm::text("Rotated."),
            learned(),
            ScriptedLlm::text("Reported."),
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
            // Turn 2 at 25 % left: a summary review, which looks into the task's conversation.
            ScriptedLlm::text("Rotated again."),
            learned(),
            ScriptedLlm::text("Reported."),
            ScriptedLlm::tool_call("q", "task_search", json!({"query": "deploy keys"})),
            ScriptedLlm::text("Nothing to keep: a one-off."),
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
            // Turn 3: reviewed two tool calls ago.
            ScriptedLlm::text("And again."),
            learned(),
            ScriptedLlm::text("Reported."),
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
        ],
        200_000,
    );
    let bot = new_bot(&core);
    quota(&core, 0.90);
    let t = new_task(&core, &bot);
    eventually(|| llm.seen.lock().unwrap().len() == 5).await;
    assert_eq!(sent_to_review(&core, t.id), [Some(true)]);
    assert_eq!(reviews(&core), []);
    assert_eq!(
        count(
            &core,
            "SELECT COUNT(*) FROM requests WHERE thread_kind = 'skill'"
        ),
        0
    );
    assert_eq!(skills::review_stats(&core, 30).unwrap().reviews, None);

    quota(&core, 0.75);
    tasks::send(&core, t.id, "once more".into()).unwrap();
    eventually(|| llm.seen.lock().unwrap().len() == 12).await;
    assert_eq!(sent_to_review(&core, t.id), [Some(true), Some(true)]);
    assert_eq!(reviews(&core), [("summary".into(), Some("done".into()))]);
    {
        let seen = llm.seen.lock().unwrap();
        let review = &seen[8];
        assert!(
            review.system[0]
                .text
                .starts_with("You review a sub-agent task")
        );
        let names: Vec<&str> = review.tools.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "memory_get",
                "memory_search",
                "skill",
                "skill_manage",
                "task_search"
            ]
        );
        let facts = texts(review).remove(0);
        for part in [
            "## Instruction\n",
            "rotate the deploy keys",
            "Rotated again.",
            "restart the agent after the swap",
            "\"user_messages\":1",
        ] {
            assert!(facts.contains(part), "{part}: {facts}");
        }
        let found = texts(&seen[9]).pop().unwrap();
        assert!(
            found.contains("[user]\n") && found.contains("rotate the deploy keys"),
            "{found}"
        );
        assert_eq!(llm.seen_opts.lock().unwrap()[8].session_id, None);
    }

    // Quota is back, so it is the once-per-task rule that stops this one.
    quota(&core, 0.0);
    tasks::send(&core, t.id, "and once more".into()).unwrap();
    eventually(|| llm.seen.lock().unwrap().len() == 17).await;
    assert_eq!(
        sent_to_review(&core, t.id),
        [Some(true), Some(true), Some(false)]
    );
    assert_eq!(reviews(&core).len(), 1);
}

/// A task row with a thread that holds its instruction; nothing runs it.
fn idle_task(core: &Arc<Core>, bot: &Bot) -> Task {
    let thread_id = thread::create(core, "task", Some(bot.id)).unwrap();
    thread::append_input(
        core,
        thread_id,
        &user("rotate the deploy keys".into()),
        "bot",
    )
    .unwrap();
    let id = core
        .db
        .with(|c| {
            c.execute(
                "INSERT INTO tasks(bot_id, thread_id, title, model, status, created_at, updated_at)
                 VALUES (?1, ?2, 'Deploy', 'test/m', 'working', 0, 0)",
                [bot.id, thread_id],
            )?;
            Ok(c.last_insert_rowid())
        })
        .unwrap();
    tasks::get(core, id).unwrap()
}

/// A request of `thread_id`, `ago` ms back.
fn requested(core: &Core, thread_id: i64, ago: i64) {
    core.db
        .with(|c| {
            c.execute(
                "INSERT INTO requests (ts, thread_id, thread_kind, provider, model, api, stop_reason, duration_ms,
                   input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                   cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                 VALUES (?1, ?2, 'task', 'test', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1)",
                [now_ms() - ago, thread_id],
            )?;
            Ok(())
        })
        .unwrap();
}

fn loop_params(core: &Core, task: &Task) -> LoopParams {
    LoopParams {
        llm: core.llm.clone(),
        model: testutil::model(200_000),
        tools: tools::coding_tools(),
        opts: StreamOptions::default(),
        max_steps: 10,
        tool_cx: ToolCx {
            thread_id: task.thread_id,
            cwd: core.data_dir.clone(),
            cancel: CancellationToken::new(),
            spill_dir: None,
            web: None,
        },
        attribution: Attribution::default(),
        slot: None,
    }
}

fn judgement() -> Judgement {
    Judgement {
        signals: Default::default(),
        hard: vec![],
        review: true,
    }
}

async fn review_of(core: &Arc<Core>, task: &Task) -> Outcome {
    let (ctx, params) = (Context::default(), loop_params(core, task));
    let turn = Turn {
        task,
        ctx: &ctx,
        params: &params,
        report: None,
        judgement: &judgement(),
    };
    after_turn(core, turn).await
}

/// 6.4: over 4 minutes after the task's last request the conversation is out of the cache, so no fork.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_task_is_reviewed_from_a_summary() {
    let (core, llm, _dir) = testutil::core(
        vec![ScriptedLlm::text("Nothing."), ScriptedLlm::text("Nothing.")],
        200_000,
    );
    let bot = new_bot(&core);
    let cold = idle_task(&core, &bot);
    requested(&core, cold.thread_id, WARM_MS + 5_000);
    assert_eq!(review_of(&core, &cold).await, Outcome::Ran(Method::Summary));
    let warm = idle_task(&core, &bot);
    requested(&core, warm.thread_id, 5_000);
    assert_eq!(review_of(&core, &warm).await, Outcome::Ran(Method::Fork));
    assert_eq!(llm.seen.lock().unwrap().len(), 2);
    assert_eq!(
        reviews(&core),
        [
            ("summary".into(), Some("done".into())),
            ("fork".into(), Some("done".into()))
        ]
    );
}

/// 6.5 and 7.7: one review at a time. A review waits for the slot while a fork could still start warm; then the
/// turn goes on and the review runs later, as a summary.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_waits_for_the_one_slot_and_then_runs_as_a_summary() {
    let (core, llm, _dir) = testutil::core(vec![ScriptedLlm::text("Nothing.")], 200_000);
    let bot = new_bot(&core);
    let t = idle_task(&core, &bot);
    // 300 ms of warmth are left.
    requested(&core, t.thread_id, WARM_MS - 300);
    let other = core.skill_review.clone().acquire_owned().await.unwrap();
    assert_eq!(review_of(&core, &t).await, Outcome::Deferred);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(llm.seen.lock().unwrap().is_empty());
    assert_eq!(reviews(&core), [("summary".into(), None)]);
    drop(other);
    eventually(|| reviews(&core) == [("summary".into(), Some("done".into()))]).await;
    assert!(
        llm.seen.lock().unwrap()[0].system[0]
            .text
            .starts_with("You review")
    );

    // Switched off: nothing waits, nothing runs.
    core.db.set_setting(MODE_KEY, &Mode::Off).unwrap();
    assert_eq!(review_of(&core, &t).await, Outcome::Stopped);
    assert_eq!(reviews(&core).len(), 1);
}

/// `ScriptedLlm`, but every request of a skill review fails.
struct ReviewFails(Arc<ScriptedLlm>);

impl Llm for ReviewFails {
    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions) -> EventStream {
        let review = ctx
            .messages
            .last()
            .is_some_and(|m| thread::plain_text(m).contains("[skill review]"));
        if !review {
            return self.0.stream(model, ctx, opts);
        }
        let message = Message::Assistant {
            content: vec![],
            provider: model.provider.clone(),
            model: model.id.clone(),
            api: model.api.clone(),
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error: Some("HTTP 500: boom".into()),
            timestamp: 0,
        };
        Box::pin(stream::iter([
            Event::Start,
            Event::Error {
                message,
                metrics: RequestMetrics::default(),
            },
        ]))
    }
}

/// A review that fails costs the turn nothing: the task ends done, is reported and merged.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_review_leaves_the_turn_to_end_and_merge() {
    let dir = tempfile::tempdir().unwrap();
    let inner = Arc::new(ScriptedLlm::new(vec![
        ScriptedLlm::tool_call(
            "c1",
            "bash",
            json!({"command": "echo task > README.md && git commit -qam task"}),
        ),
        ScriptedLlm::text("Edited"),
        learned(),
        ScriptedLlm::text("Reported."),
        ScriptedLlm::text("Relayed"),
        ScriptedLlm::text(NOOP),
    ]));
    let catalog = Arc::new(router::Catalog::from_models(vec![testutil::model(200_000)]));
    let core = Core::open_in_memory(
        dir.path().to_path_buf(),
        Arc::new(ReviewFails(inner.clone())),
        catalog,
    )
    .unwrap();
    let bot = new_bot(&core);
    let repo = crate::worktree::tests::temp_repo();
    let project = crate::projects::create(&core, repo.path().to_str().unwrap(), None, None)
        .unwrap()
        .project;
    let input = TaskInput {
        project_id: Some(project.id),
        ..TaskInput::brief("Edit", "edit the readme")
    };
    let t = tasks::create(&core, bot.id, &input).unwrap();
    eventually(|| tasks::get(&core, t.id).unwrap().status == "done").await;
    assert_eq!(reviews(&core), [("fork".into(), Some("failed".into()))]);
    assert_eq!(tasks::get(&core, t.id).unwrap().merge_state, "merged");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
        "task\n"
    );
    assert_eq!(sent_to_review(&core, t.id), [Some(true)]);
    // The bot got the task's report.
    eventually(|| inner.seen.lock().unwrap().len() >= 5).await;
    let told = texts(&inner.seen.lock().unwrap()[4]).join("\n");
    assert!(told.contains("outcome: rotated"), "{told}");
    // The failed request is in stats too.
    assert_eq!(
        count(
            &core,
            "SELECT COUNT(*) FROM requests WHERE thread_kind = 'skill'"
        ),
        1
    );
}

/// A review the app stopped in is not run again; what it left is cleared at the next start.
#[tokio::test(flavor = "multi_thread")]
async fn start_clears_what_a_cut_off_review_left() {
    let (core, _llm, _dir) = testutil::core(vec![], 200_000);
    let bot = new_bot(&core);
    let t = idle_task(&core, &bot);
    let thread_id = thread::create(&core, "skill", Some(bot.id)).unwrap();
    thread::append_input(&core, thread_id, &user("[skill review]".into()), "system").unwrap();
    core.db
        .with(|c| {
            c.execute("INSERT INTO journal(thread_id, state, updated_at) VALUES (?1, '{}', 0)", [thread_id])?;
            c.execute(
                "INSERT INTO skill_reviews (ts, task_id, tool_calls, method) VALUES (0, ?1, 7, 'fork')",
                [t.id],
            )?;
            Ok(())
        })
        .unwrap();
    sweep(&core).unwrap();
    assert_eq!(
        count(
            &core,
            "SELECT COUNT(*) FROM events e JOIN threads t ON t.id = e.thread_id WHERE t.kind = 'skill'"
        ),
        0
    );
    assert_eq!(count(&core, "SELECT COUNT(*) FROM journal"), 0);
    assert_eq!(reviews(&core), [("fork".into(), Some("failed".into()))]);
    // The task's own thread is untouched.
    assert_eq!(thread::load_live(&core, t.thread_id).unwrap().1.len(), 1);
}

// ---------------------------------------------------------------------------------------------------------------
// The repository's skills (7.7, SK-P1).

const DEPLOY: &str = ".claude/skills/deploy/SKILL.md";

/// A project whose repository has the skill `deploy`, and a task in it that may change `README.md` only.
fn repo_task(core: &Arc<Core>, bot: &Bot) -> (tempfile::TempDir, Task) {
    let repo = crate::worktree::tests::temp_repo();
    std::fs::create_dir_all(repo.path().join(".claude/skills/deploy")).unwrap();
    std::fs::write(
        repo.path().join(DEPLOY),
        "---\nname: deploy\ndescription: Deploying\n---\nBody.\n",
    )
    .unwrap();
    crate::worktree::tests::sh(repo.path(), "git add -A && git commit -qm skill");
    let project = crate::projects::create(core, repo.path().to_str().unwrap(), None, None)
        .unwrap()
        .project;
    let mut input = TaskInput {
        project_id: Some(project.id),
        ..TaskInput::brief("Edit", "edit the readme")
    };
    input.scope.paths = vec!["README.md".into()];
    (repo, tasks::create(core, bot.id, &input).unwrap())
}

fn bash(id: &str, command: &str) -> Vec<Content> {
    ScriptedLlm::tool_call(id, "bash", json!({ "command": command }))
}

/// The review's two calls: read `deploy`, fix it.
fn fix_deploy() -> [Vec<Content>; 3] {
    [
        ScriptedLlm::tool_call("s1", "skill", json!({"name": "deploy"})),
        ScriptedLlm::tool_call(
            "s2",
            "skill_manage",
            json!({"action": "patch", "name": "deploy", "old": "Body", "new": "The old key last"}),
        ),
        ScriptedLlm::text("Fixed deploy."),
    ]
}

fn log(dir: &std::path::Path, rev: &str) -> Vec<String> {
    crate::worktree::git(dir, &["log", "--format=%s", rev])
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// 7.7: the review fixes the repository's skill in the task's worktree (what it reads there is the branch's
/// text), the harness commits it to the task's branch apart from the task's commit, the integration takes it
/// along although the task's scope does not name the file, and a pull request's body would name it. Undoing
/// it after the integration is a small new task.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_fixes_a_repository_skill_in_the_worktree_and_the_branch_carries_it() {
    let [read, patch, said] = fix_deploy();
    let (core, llm, _dir) = testutil::core(
        vec![
            bash("c1", "echo task > README.md && git commit -qam task"),
            ScriptedLlm::text("Edited."),
            learned(),
            ScriptedLlm::text("Reported."),
            read,
            patch,
            said,
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
            // The undo task.
            ScriptedLlm::text("Undone."),
            ScriptedLlm::text("Nothing to report."),
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
            ScriptedLlm::text(NOOP),
        ],
        200_000,
    );
    let bot = new_bot(&core);
    let (repo, t) = repo_task(&core, &bot);
    let main = repo.path();
    eventually(|| tasks::get(&core, t.id).unwrap().status == "done").await;
    let done = tasks::get(&core, t.id).unwrap();
    assert_eq!(done.merge_state, "merged", "{:?}", done.result);
    assert_eq!(
        reviews(&core),
        [("fork".into(), Some("done".into()))],
        "the review ran before the integration"
    );
    // The main checkout got the fix through the merge, as a commit of its own on top of the task's.
    let text = std::fs::read_to_string(main.join(DEPLOY)).unwrap();
    assert!(text.contains("The old key last."), "{text}");
    let subject = format!("skills: deploy (review of task #{})", t.id);
    assert_eq!(
        log(main, "main")[..2],
        [subject.clone(), "task".to_string()]
    );
    let files = crate::worktree::git(main, &["show", "--name-only", "--format=", "main"]).unwrap();
    assert_eq!(files, DEPLOY);
    // The history has it as the review's change to a repository skill, with the task.
    let skill = skills::find(
        &core,
        View {
            bot: Some(bot.id),
            project: t.project_id,
        },
        "deploy",
    )
    .unwrap();
    assert_eq!(skill.kind, Kind::Repo);
    let line = skills::events(&core, skill.id).unwrap()[0].clone();
    assert_eq!(
        (line.action.as_str(), line.actor.as_str(), line.task_id),
        ("patched", "review", Some(t.id))
    );
    assert!(line.revertable && !line.changed_since);
    // The end of a pull request's body names it.
    let body = crate::worktree::pr_body(&core, t.id, "Edits the readme.\n").unwrap();
    assert!(body.starts_with("Edits the readme.\n\nSkills fixed by the skill review"));
    assert!(body.trim_end().ends_with("`deploy`"), "{body}");
    {
        // The review was told it may fix the repository's skill.
        let seen = llm.seen.lock().unwrap();
        let told = texts(&seen[4]);
        assert!(
            told[told.len() - 1].contains("- deploy [the repository's]: Deploying\n")
                || told[told.len() - 1].ends_with("- deploy [the repository's]: Deploying"),
            "{told:?}"
        );
    }

    // Undoing after the integration: a small task of the same project, told what to copy where.
    eventually(|| llm.seen.lock().unwrap().len() >= 9).await;
    let before = tasks::list(&core, None, true).unwrap().len();
    tasks::revert_skill_event(&core, line.id, false).unwrap();
    let all = tasks::list(&core, None, true).unwrap();
    assert_eq!(all.len(), before + 1);
    let undo = all.iter().max_by_key(|x| x.id).unwrap().clone();
    assert_eq!(
        (undo.project_id, undo.role.as_deref()),
        (t.project_id, Some("smol"))
    );
    assert!(
        undo.instruction
            .contains(&format!("Make `{DEPLOY}` an exact copy of `")),
        "{}",
        undo.instruction
    );
    let lines = skills::events(&core, skill.id).unwrap();
    assert_eq!(
        (
            lines[0].action.as_str(),
            lines[0].task_id,
            lines[1].revertable
        ),
        ("reverted", Some(undo.id), false)
    );
    assert!(tasks::revert_skill_event(&core, line.id, false).is_err());
    eventually(|| tasks::get(&core, undo.id).unwrap().status == "done").await;
    // Nothing wrote the main checkout from here.
    assert!(
        std::fs::read_to_string(main.join(DEPLOY))
            .unwrap()
            .contains("The old key last.")
    );
}

/// 7.7: with the project's switch off the review leaves the repository's skill alone, and the turn is
/// integrated as ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_leaves_the_repository_skill_alone_when_the_project_says_so() {
    let [read, patch, said] = fix_deploy();
    let (core, llm, _dir) = testutil::core(
        vec![
            bash("c1", "echo task > README.md && git commit -qam task"),
            ScriptedLlm::text("Edited."),
            learned(),
            ScriptedLlm::text("Reported."),
            read,
            patch,
            said,
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
        ],
        200_000,
    );
    let bot = new_bot(&core);
    let (repo, t) = repo_task(&core, &bot);
    skills::set_repo_autofix(&core, t.project_id.unwrap(), false).unwrap();
    eventually(|| tasks::get(&core, t.id).unwrap().status == "done").await;
    assert_eq!(tasks::get(&core, t.id).unwrap().merge_state, "merged");
    assert_eq!(log(repo.path(), "main")[0], "task");
    assert!(
        std::fs::read_to_string(repo.path().join(DEPLOY))
            .unwrap()
            .contains("Body.")
    );
    assert_eq!(
        count(&core, "SELECT COUNT(*) FROM skill_events"),
        0,
        "refused, so no history line"
    );
    let seen = llm.seen.lock().unwrap();
    let told = texts(&seen[4]);
    assert!(
        told[told.len() - 1].contains("- deploy [the repository's]: Deploying (read only here)"),
        "{told:?}"
    );
    let last = texts(&seen[6]);
    assert!(
        last[last.len() - 1].contains("switched off"),
        "the tool said why: {last:?}"
    );
}

/// 7.7: on a branch that is held the fix stays a commit of the branch (the main checkout does not get it), and
/// undoing it is the task's own work on that branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_branch_keeps_the_fix_and_the_task_itself_undoes_it() {
    let [read, patch, said] = fix_deploy();
    let held = |id: &str| {
        ScriptedLlm::tool_call(
            id,
            "task_report",
            json!({"outcome": "edited", "decisions": [], "hold_merge": true,
                "learned": ["the key server wants the old key last", "restart the agent after the swap"]}),
        )
    };
    let (core, llm, _dir) = testutil::core(
        vec![
            bash("c1", "echo task > README.md && git commit -qam task"),
            ScriptedLlm::text("Edited."),
            held("r1"),
            ScriptedLlm::text("Reported."),
            read,
            patch,
            said,
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
            // The undo, by the same task on its branch.
            bash(
                "c2",
                "git checkout -q HEAD~1 -- .claude/skills/deploy/SKILL.md && git commit -qm 'skills: undo'",
            ),
            ScriptedLlm::text("Undone."),
            held("r2"),
            ScriptedLlm::text("Reported."),
            ScriptedLlm::text("Relayed"),
            ScriptedLlm::text(NOOP),
        ],
        200_000,
    );
    let bot = new_bot(&core);
    let (repo, t) = repo_task(&core, &bot);
    let main = repo.path();
    eventually(|| tasks::get(&core, t.id).unwrap().status == "done").await;
    let done = tasks::get(&core, t.id).unwrap();
    assert_eq!(done.merge_state, "held");
    let branch = crate::worktree::branch_name(t.id);
    assert_eq!(
        log(main, &branch)[..2],
        [
            format!("skills: deploy (review of task #{})", t.id),
            "task".to_string()
        ]
    );
    assert_eq!(log(main, "main")[0], "skill");
    assert!(
        std::fs::read_to_string(main.join(DEPLOY))
            .unwrap()
            .contains("Body.")
    );
    let tree = std::path::PathBuf::from(done.worktree.unwrap());
    assert!(
        std::fs::read_to_string(tree.join(DEPLOY))
            .unwrap()
            .contains("The old key last.")
    );
    assert!(
        crate::worktree::git(&tree, &["status", "--porcelain"])
            .unwrap()
            .is_empty()
    );

    eventually(|| llm.seen.lock().unwrap().len() >= 9).await;
    let skill_id = count(&core, "SELECT id FROM skills WHERE name = 'deploy'");
    let line = skills::events(&core, skill_id).unwrap()[0].clone();
    assert!(line.revertable && !line.changed_since);
    let tasks_before = tasks::list(&core, None, true).unwrap().len();
    tasks::revert_skill_event(&core, line.id, false).unwrap();
    assert_eq!(
        tasks::list(&core, None, true).unwrap().len(),
        tasks_before,
        "no new task"
    );
    eventually(|| llm.seen.lock().unwrap().len() >= 13).await;
    eventually(|| tasks::get(&core, t.id).unwrap().status == "done").await;
    {
        let seen = llm.seen.lock().unwrap();
        let asked = texts(&seen[9]);
        assert!(
            asked[asked.len() - 1].contains(&format!("Make `{DEPLOY}` an exact copy of `")),
            "{asked:?}"
        );
    }
    assert_eq!(log(main, &branch)[0], "skills: undo");
    assert!(
        std::fs::read_to_string(tree.join(DEPLOY))
            .unwrap()
            .contains("Body.")
    );
    let lines = skills::events(&core, skill_id).unwrap();
    assert_eq!(
        (lines[0].action.as_str(), lines[0].task_id),
        ("reverted", Some(t.id))
    );
    // The second turn is not reviewed again (once per task), so nothing else was committed.
    assert_eq!(reviews(&core).len(), 1);
}
