//! OWNER: CoreIssues. Picks queued issues and starts workers.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::broadcast::error::RecvError;

use crate::i18n::{BudgetScope, Msg};
use crate::{
    Core, CoreEvent, Notification, NotificationKind, github, issues, notify, projects, worker,
};

pub const DEFAULT_MAX_CONCURRENT: usize = 2;
const DEFAULT_GITHUB_SYNC_SECS: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub issue_id: i64,
    pub project_id: i64,
    pub priority: i64,
    pub created_at: i64,
    /// Every dependency is `done`.
    pub deps_done: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectLoad {
    pub running: usize,
    pub concurrency: usize,
    pub over_budget: bool,
}

/// Queued issues to start now: priority desc, then oldest first; skips unmet deps, over-budget projects
/// and full projects; stops at the global limit.
pub fn select(
    candidates: &[Candidate],
    projects: &HashMap<i64, ProjectLoad>,
    running_total: usize,
    global_limit: usize,
) -> Vec<i64> {
    let mut sorted: Vec<&Candidate> = candidates.iter().collect();
    sorted.sort_by_key(|c| (std::cmp::Reverse(c.priority), c.created_at, c.issue_id));
    let mut running: HashMap<i64, usize> =
        projects.iter().map(|(id, p)| (*id, p.running)).collect();
    let mut total = running_total;
    let mut picked = Vec::new();
    for c in sorted {
        if total >= global_limit {
            break;
        }
        let Some(p) = projects.get(&c.project_id) else {
            continue;
        };
        let n = running.get_mut(&c.project_id).unwrap();
        if !c.deps_done || p.over_budget || *n >= p.concurrency {
            continue;
        }
        *n += 1;
        total += 1;
        picked.push(c.issue_id);
    }
    picked
}

/// One scheduling pass: applies the budget gate, then moves the selected issues to `running`.
/// Returns the started issue ids (the caller spawns their workers).
pub async fn tick(core: &Core) -> anyhow::Result<Vec<i64>> {
    let candidates = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT i.id, i.project_id, i.priority, i.created_at,
               NOT EXISTS (SELECT 1 FROM issue_deps d JOIN issues x ON x.id = d.depends_on
                           WHERE d.issue_id = i.id AND x.state != 'done')
             FROM issues i WHERE i.state = 'queued'",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Candidate {
                issue_id: r.get(0)?,
                project_id: r.get(1)?,
                priority: r.get(2)?,
                created_at: r.get(3)?,
                deps_done: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let running: HashMap<i64, usize> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT project_id, COUNT(*) FROM issues WHERE state = 'running' GROUP BY project_id",
        )?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as usize))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    let mut loads = HashMap::new();
    for p in projects::list(core)? {
        let over_budget = match p.budget_usd {
            Some(b) => projects::spent_usd(core, p.id)? >= b,
            None => false,
        };
        let holding = candidates.iter().any(|c| c.project_id == p.id);
        budget_gate(core, &p, over_budget && holding).await?;
        loads.insert(
            p.id,
            ProjectLoad {
                running: running.get(&p.id).copied().unwrap_or(0),
                concurrency: p.concurrency.max(1) as usize,
                over_budget,
            },
        );
    }
    let limit = core
        .db
        .setting::<usize>("max_concurrent_issues")?
        .unwrap_or(DEFAULT_MAX_CONCURRENT);
    let mut started = Vec::new();
    for id in select(&candidates, &loads, running.values().sum(), limit) {
        if issues::transition(core, id, Some("queued"), "running")? {
            started.push(id);
        }
    }
    Ok(started)
}

/// Sends BudgetExceeded once per hold; clears the flag when the project is no longer held.
async fn budget_gate(core: &Core, p: &projects::Project, held: bool) -> anyhow::Result<()> {
    let flagged: bool = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT budget_hold FROM projects WHERE id = ?1",
            [p.id],
            |r| r.get(0),
        )?)
    })?;
    if held == flagged {
        return Ok(());
    }
    core.db.with(|c| {
        c.execute(
            "UPDATE projects SET budget_hold = ?2 WHERE id = ?1",
            (p.id, held),
        )?;
        Ok(())
    })?;
    if held {
        let spent = projects::spent_usd(core, p.id)?;
        let lang = crate::i18n::lang(core);
        notify::send(
            core,
            Notification {
                kind: NotificationKind::BudgetExceeded,
                title: Msg::BudgetExceeded(BudgetScope::Project(&p.name)).text(lang),
                body: Msg::ProjectHeldBody {
                    spent,
                    limit: p.budget_usd.unwrap_or_default(),
                }
                .text(lang),
                link: None,
                issue_id: None,
                bot_id: p.bot_id,
            },
        )
        .await?;
    }
    Ok(())
}

/// Issues left `running` by a previous process go back to the queue.
pub fn requeue_orphans(core: &Core) -> anyhow::Result<usize> {
    let ids: Vec<i64> = core.db.with(|c| {
        let mut st = c.prepare("SELECT id FROM issues WHERE state = 'running'")?;
        Ok(st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    for &id in &ids {
        issues::transition(core, id, Some("running"), "queued")?;
    }
    Ok(ids.len())
}

fn spawn_worker(core: Arc<Core>, id: i64) {
    tokio::spawn(async move {
        let res = AssertUnwindSafe(worker::run_issue(core.clone(), id))
            .catch_unwind()
            .await;
        let err = match res {
            Ok(Ok(())) => return,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => "worker panicked".to_string(),
        };
        tracing::error!("issue {id}: {err}");
        let _ = issues::add_comment(&core, id, "agent", &format!("Worker error: {err}"));
        if let Err(e) = issues::transition(&core, id, Some("running"), "failed") {
            tracing::error!("issue {id}: marking failed: {e:#}");
        }
    });
}

/// Requeues orphans, then schedules on every issue change and every few seconds; also runs GitHub import.
pub fn start(core: Arc<Core>) {
    if let Err(e) = requeue_orphans(&core) {
        tracing::error!("requeue orphaned issues: {e:#}");
    }
    let c = core.clone();
    tokio::spawn(async move {
        let mut rx = c.events.subscribe();
        let mut every = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = every.tick() => {}
                ev = rx.recv() => match ev {
                    Ok(CoreEvent::IssueChanged { .. }) | Err(RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(RecvError::Closed) => break,
                },
            }
            match tick(&c).await {
                Ok(ids) => ids.into_iter().for_each(|id| spawn_worker(c.clone(), id)),
                Err(e) => tracing::error!("scheduler tick: {e:#}"),
            }
        }
    });
    tokio::spawn(async move {
        loop {
            github::sync_all(&core).await;
            let secs = core
                .db
                .setting::<u64>("github_sync_interval_secs")
                .ok()
                .flatten()
                .unwrap_or(DEFAULT_GITHUB_SYNC_SECS);
            tokio::time::sleep(Duration::from_secs(secs.max(30))).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(
        issue_id: i64,
        project_id: i64,
        priority: i64,
        created_at: i64,
        deps_done: bool,
    ) -> Candidate {
        Candidate {
            issue_id,
            project_id,
            priority,
            created_at,
            deps_done,
        }
    }

    fn load(running: usize, concurrency: usize, over_budget: bool) -> ProjectLoad {
        ProjectLoad {
            running,
            concurrency,
            over_budget,
        }
    }

    #[test]
    fn priority_then_age() {
        let c = [
            cand(1, 1, 0, 10, true),
            cand(2, 1, 5, 30, true),
            cand(3, 1, 5, 20, true),
            cand(4, 1, 0, 5, true),
        ];
        let p = HashMap::from([(1, load(0, 10, false))]);
        assert_eq!(select(&c, &p, 0, 10), vec![3, 2, 4, 1]);
        assert_eq!(select(&c, &p, 0, 2), vec![3, 2]);
        assert_eq!(select(&c, &p, 2, 2), Vec::<i64>::new());
    }

    #[test]
    fn deps_must_be_done() {
        let c = [cand(1, 1, 9, 0, false), cand(2, 1, 0, 0, true)];
        let p = HashMap::from([(1, load(0, 5, false))]);
        assert_eq!(select(&c, &p, 0, 5), vec![2]);
    }

    #[test]
    fn per_project_concurrency_and_global_limit() {
        let c = [
            cand(1, 1, 9, 0, true),
            cand(2, 1, 8, 0, true),
            cand(3, 2, 7, 0, true),
            cand(4, 2, 6, 0, true),
        ];
        let p = HashMap::from([(1, load(0, 1, false)), (2, load(1, 2, false))]);
        assert_eq!(select(&c, &p, 1, 10), vec![1, 3]);
        assert_eq!(select(&c, &p, 1, 2), vec![1]);
    }

    #[test]
    fn budget_holds_project() {
        let c = [cand(1, 1, 9, 0, true), cand(2, 2, 0, 0, true)];
        let p = HashMap::from([(1, load(0, 1, true)), (2, load(0, 1, false))]);
        assert_eq!(select(&c, &p, 0, 5), vec![2]);
    }

    #[tokio::test]
    async fn tick_respects_budget_and_deps() {
        use crate::issues::{IssueInput, create, queue};
        use crate::projects::tests::{core_with, temp_repo, test_project};
        let tmp = tempfile::tempdir().unwrap();
        let repo = temp_repo();
        let core = core_with(Arc::new(router::ScriptedLlm::default()), tmp.path());
        let p = test_project(&core, repo.path());
        let a = create(
            &core,
            &IssueInput {
                project_id: p.id,
                title: "a".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let b = create(
            &core,
            &IssueInput {
                project_id: p.id,
                title: "b".into(),
                priority: 5,
                deps: vec![a.id],
                ..Default::default()
            },
        )
        .unwrap();
        queue(&core, a.id).unwrap();
        queue(&core, b.id).unwrap();
        // b has higher priority but depends on a.
        assert_eq!(tick(&core).await.unwrap(), vec![a.id]);
        // Concurrency 1: nothing else starts while a runs.
        assert!(tick(&core).await.unwrap().is_empty());

        assert_eq!(requeue_orphans(&core).unwrap(), 1);
        core.db
            .with(|c| {
                c.execute("UPDATE projects SET budget_usd = 1.0 WHERE id = ?1", [p.id])?;
                c.execute(
                    "INSERT INTO requests (ts, thread_kind, issue_id, provider, model, api, stop_reason, duration_ms, input_tokens, output_tokens,
                       cache_read_tokens, cache_write_tokens, cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                     VALUES (0, 'worker', ?1, 't', 'm', 'a', 'stop', 0, 0, 0, 0, 0, 0, 0, 0, 0, 2.0, 2.0, 0)",
                    [a.id],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(tick(&core).await.unwrap().is_empty());
        let hold: bool = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT budget_hold FROM projects WHERE id = ?1",
                    [p.id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(hold);
    }
}
