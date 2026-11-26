//! What the settings tab of the skills screen shows besides the list and the history (design-skills 10.1): how
//! many finished tasks went on to a review and what reviews and curator rounds cost (6.5 item 6), and the
//! per-project switch "fix the repository's skills automatically" (7.7).

use rusqlite::params;

use super::*;

/// Reviews and their cost over a window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReviewStats {
    pub since: i64,
    /// Tasks that finished as done in the window.
    pub tasks_done: i64,
    /// Reviews and curator rounds that ran (one `skill` thread each); None = no `skill` request was ever
    /// recorded, so there is nothing to report yet (not zero).
    pub reviews: Option<i64>,
    /// Their cost in USD (requests of kind `skill`); None as for `reviews`.
    pub cost_usd: Option<f64>,
}

/// Over the last `days` days. Reviews and curator rounds are told apart only by their thread, which is gone after
/// the run (6.4), so both are counted.
/// ponytail: counts curator threads as reviews too; narrow it once the review (SK-R2) keeps its own record.
pub fn review_stats(core: &Core, days: i64) -> anyhow::Result<ReviewStats> {
    let since = now_ms() - days * 86_400_000;
    core.db.with(|c| {
        let tasks_done: i64 = c.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status = 'done' AND COALESCE(finished_at, updated_at) >= ?1",
            [since],
            |r| r.get(0),
        )?;
        let ever: bool = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM requests WHERE thread_kind = 'skill')",
            [],
            |r| r.get(0),
        )?;
        let (reviews, cost): (i64, f64) = c.query_row(
            "SELECT COUNT(DISTINCT thread_id), COALESCE(SUM(cost_total), 0) FROM requests
             WHERE thread_kind = 'skill' AND ts >= ?1",
            params![since],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(ReviewStats {
            since,
            tasks_done,
            reviews: ever.then_some(reviews),
            cost_usd: ever.then_some(cost),
        })
    })
}

/// A project and its switch.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectSwitch {
    pub id: i64,
    pub name: String,
    pub repo_autofix: bool,
}

/// Every project still registered, by name.
pub fn project_switches(core: &Core) -> anyhow::Result<Vec<ProjectSwitch>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, name, skills_repo_autofix FROM projects WHERE archived_at IS NULL ORDER BY name",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok(ProjectSwitch {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    repo_autofix: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    })
}

/// Whether the review may fix the skills inside the repository of `project_id` (default on; 7.7).
pub fn repo_autofix(conn: &Connection, project_id: i64) -> anyhow::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT skills_repo_autofix FROM projects WHERE id = ?1",
            [project_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

pub fn set_repo_autofix(core: &Core, project_id: i64, on: bool) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE projects SET skills_repo_autofix = ?2 WHERE id = ?1",
            params![project_id, on],
        )?)
    })?;
    anyhow::ensure!(n == 1, "no project #{project_id}");
    Ok(())
}
