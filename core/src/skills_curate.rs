//! OWNER: Skills. Curation (design-skills 8, SK-C1 and SK-C2). The part without an LLM (8.2, 8.4) counts for
//! every skill the "days it could have been used" (local days on which a task ran in its scope) since it was last
//! read, marks it stale at 20 such days and puts it away at 40. Managed skills go to `skills-managed/.archive/`,
//! the user's global and per-bot skills to `skills-stash/<skill id>/`, and both come back from `origin_dir`.
//! External (N5) and repository (N4) skills are only marked stale ("soon put away", "unused"), never moved.
//! Merging (8.3, `merge`) follows a pass: pairs alike by numbers, one request to a model only when there are
//! some, the merged skills put away with `merged_into`. Nothing is ever deleted here (K9).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::skills::{self, Kind, Scope, Skill};
use crate::{Core, now_ms};

/// Settings: opportunity days unused before a skill is marked stale, and before it is put away (8.2).
pub const STALE_DAYS_KEY: &str = "skills_stale_days";
pub const ARCHIVE_DAYS_KEY: &str = "skills_archive_days";
pub const STALE_DAYS_DEFAULT: i64 = 20;
pub const ARCHIVE_DAYS_DEFAULT: i64 = 40;
/// Setting: `Status`, when curation first looked and last ran, and what the last pass did.
pub const STATUS_KEY: &str = "skills_curation";
/// An idle pass runs at most this often (8.1).
pub const INTERVAL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// One pass at a time, the button's and the idle one's.
static PASS: Mutex<()> = Mutex::new(());

/// What a pass did (or, dry, would do) to one skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub skill_id: i64,
    pub name: String,
    pub kind: Kind,
    /// stale | archived | merged (put away into `into`) | rewritten (a skill others were merged into, or one made
    /// shorter) | created (a new skill others were merged into)
    pub action: String,
    /// Opportunity days since the skill was last read (or found, or restored).
    pub days: i64,
    /// archived: unused | project_removed (`skills.archive_reason` `scope_removed`)
    pub reason: Option<String>,
    /// archived: where the directory went (dry: would go).
    pub to: Option<String>,
    /// merged: the name of the skill it was merged into.
    #[serde(default)]
    pub into: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub skill_id: i64,
    pub name: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub at: i64,
    pub dry_run: bool,
    /// The history lines of this pass share it, so the pass can be undone at once (8.4).
    pub group_id: String,
    pub changes: Vec<Change>,
    pub failed: Vec<Failed>,
    /// Skills alike enough to ask a model whether they are one (8.3); a dry run stops at these.
    #[serde(default)]
    pub candidates: Vec<merge::Candidate>,
    /// Why the candidates were not merged (no bot to ask with, the request failed).
    #[serde(default)]
    pub merge_error: Option<String>,
}

/// Kept in `STATUS_KEY`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The first time curation looked. Days before it are not counted, so installing it does not put away
    /// every old skill at once (8.1, as Hermes does).
    pub first_at: Option<i64>,
    pub last_at: Option<i64>,
    /// The last pass that was not a dry run.
    pub last: Option<Report>,
}

pub fn status(core: &Core) -> anyhow::Result<Status> {
    Ok(core.db.setting(STATUS_KEY)?.unwrap_or_default())
}

/// (stale, archive) opportunity days from the settings; archive is never below stale.
pub fn thresholds(core: &Core) -> anyhow::Result<(i64, i64)> {
    let stale = core
        .db
        .setting(STALE_DAYS_KEY)?
        .unwrap_or(STALE_DAYS_DEFAULT)
        .max(1);
    let archive = core
        .db
        .setting(ARCHIVE_DAYS_KEY)?
        .unwrap_or(ARCHIVE_DAYS_DEFAULT)
        .max(stale);
    Ok((stale, archive))
}

/// Opportunity days of every present, loadable, not archived skill (the settings list shows "N days left").
pub fn idle_days(core: &Core) -> anyhow::Result<HashMap<i64, i64>> {
    let first_at = status(core)?.first_at;
    let skills = core.db.with(|c| skills::list(c))?;
    core.db.with(|c| days_of(c, &skills, first_at))
}

fn days_of(
    c: &Connection,
    skills: &[Skill],
    first_at: Option<i64>,
) -> anyhow::Result<HashMap<i64, i64>> {
    let activity = Activity::load(c, skills, first_at)?;
    let mut out = HashMap::new();
    for s in skills.iter().filter(|s| counted(s)) {
        out.insert(s.id, activity.since(c, s, first_at)?);
    }
    Ok(out)
}

/// A skill the clock runs for: on disk, loadable, not put away.
fn counted(s: &Skill) -> bool {
    s.state != "archived" && s.missing_at.is_none() && s.problem.is_none()
}

/// The local days on which a task made a request, with the task's bot and project.
struct Activity(Vec<(String, i64, Option<i64>)>);

impl Activity {
    fn load(c: &Connection, skills: &[Skill], first_at: Option<i64>) -> anyhow::Result<Self> {
        let since = skills
            .iter()
            .filter(|s| counted(s))
            .map(|s| start(c, s, first_at))
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .min()
            .unwrap_or(i64::MAX);
        let mut st = c.prepare(
            "SELECT date(r.ts / 1000, 'unixepoch', 'localtime') AS d, t.bot_id, t.project_id
             FROM requests r JOIN tasks t ON t.thread_id = r.thread_id
             WHERE r.ts > ?1 GROUP BY d, t.bot_id, t.project_id",
        )?;
        let rows = st
            .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self(rows))
    }

    /// Days after the day the clock of `s` started on which a task ran where `s` is seen (8.2: a bot's own skill
    /// counts that bot's tasks, a project's its tasks, a global one every task).
    fn since(&self, c: &Connection, s: &Skill, first_at: Option<i64>) -> anyhow::Result<i64> {
        let from: String = c.query_row(
            "SELECT date(?1 / 1000, 'unixepoch', 'localtime')",
            [start(c, s, first_at)?],
            |r| r.get(0),
        )?;
        let scope = s.scope();
        let mut days: Vec<&str> = self
            .0
            .iter()
            .filter(|(d, bot, project)| {
                *d > from
                    && match scope {
                        Scope::All => true,
                        Scope::Bot(id) => *bot == id,
                        Scope::Project(id) => *project == Some(id),
                    }
            })
            .map(|(d, _, _)| d.as_str())
            .collect();
        days.sort_unstable();
        days.dedup();
        Ok(days.len() as i64)
    }
}

/// When the clock of `s` started: its last read, else when it was found; a restore starts it again (8.4).
fn start(c: &Connection, s: &Skill, first_at: Option<i64>) -> anyhow::Result<i64> {
    let restored: Option<i64> = c.query_row(
        "SELECT MAX(ts) FROM skill_events WHERE skill_id = ?1 AND action = 'restored'",
        [s.id],
        |r| r.get(0),
    )?;
    Ok([Some(s.created_at), s.last_read_at, restored, first_at]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(s.created_at))
}

/// Whether the skill may be moved away: managed skills and the user's global and per-bot ones, unless locked,
/// pinned, disabled (a switched-off skill is not read, which says nothing about its use, 8.4) or a link (4.3).
fn movable(s: &Skill) -> bool {
    matches!(s.kind, Kind::Managed | Kind::Bot | Kind::Shared)
        && !s.locked
        && !s.pinned
        && !s.disabled
        && !is_link(Path::new(&s.dir))
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Where an archived skill goes: managed ones under `skills-managed/.archive/<scope>/`, the user's under
/// `skills-stash/<skill id>/`, as the directory name it had. Something there already (a skill whose creation was
/// undone into the same place) gets a time suffix.
pub(crate) fn stash_target(data_dir: &Path, s: &Skill, now: i64) -> anyhow::Result<PathBuf> {
    let from = Path::new(&s.dir);
    let name = from
        .file_name()
        .ok_or_else(|| anyhow!("bad skill directory {}", s.dir))?
        .to_string_lossy()
        .into_owned();
    let parent = match (s.kind, s.scope()) {
        (Kind::Managed, Scope::Project(id)) => skills::managed_dir(data_dir)
            .join(".archive")
            .join(format!("project-{id}")),
        (Kind::Managed, Scope::Bot(id)) => skills::managed_dir(data_dir)
            .join(".archive")
            .join(format!("bot-{id}")),
        (Kind::Managed, Scope::All) => skills::managed_dir(data_dir).join(".archive"),
        _ => data_dir.join("skills-stash").join(s.id.to_string()),
    };
    let to = parent.join(&name);
    Ok(if to.exists() {
        parent.join(format!("{name}-{now}"))
    } else {
        to
    })
}

/// Projects still registered (the rest have had their managed skills put away, 8.2).
fn live_projects(c: &Connection) -> rusqlite::Result<Vec<i64>> {
    c.prepare("SELECT id FROM projects WHERE archived_at IS NULL")?
        .query_map([], |r| r.get(0))?
        .collect()
}

/// A pass now (the button): the part without a model, then merging. `dry_run` only says what would happen, and
/// asks no model.
pub async fn run(core: &Core, dry_run: bool) -> anyhow::Result<Report> {
    let mut report = run_at(core, now_ms(), dry_run)?;
    merge::after(core, None, &mut report).await;
    Ok(report)
}

/// The idle pass in `bot`'s serial slot (`bots.rs`), then merging with that bot's model.
pub async fn idle(core: &Core, bot: i64, now: i64) -> anyhow::Result<Option<Report>> {
    let Some(mut report) = idle_pass(core, now)? else {
        return Ok(None);
    };
    merge::after(core, Some(bot), &mut report).await;
    Ok(Some(report))
}

/// Whether an idle pass is due: never ran, or the last one was `INTERVAL_MS` ago.
pub fn due(core: &Core, now: i64) -> anyhow::Result<bool> {
    Ok(status(core)?.last_at.is_none_or(|l| now - l >= INTERVAL_MS))
}

/// The idle pass without merging. The very first one only starts the clock (8.1).
pub fn idle_pass(core: &Core, now: i64) -> anyhow::Result<Option<Report>> {
    let st = status(core)?;
    if st.first_at.is_none() {
        core.db.set_setting(
            STATUS_KEY,
            &Status {
                first_at: Some(now),
                last_at: Some(now),
                last: None,
            },
        )?;
        return Ok(None);
    }
    run_at(core, now, false).map(Some)
}

pub fn run_at(core: &Core, now: i64, dry_run: bool) -> anyhow::Result<Report> {
    let _pass = PASS.lock().unwrap_or_else(|e| e.into_inner());
    skills::sync(core)?;
    let mut st = status(core)?;
    let first_at = Some(st.first_at.unwrap_or(now));
    let (stale_days, archive_days) = thresholds(core)?;
    let all = core.db.with(|c| skills::list(c))?;
    let (days, projects) = core
        .db
        .with(|c| Ok((days_of(c, &all, first_at)?, live_projects(c)?)))?;
    let mut report = Report {
        at: now,
        dry_run,
        group_id: format!("curation-{now}"),
        ..Report::default()
    };
    for s in all.iter().filter(|s| counted(s) && !s.pinned) {
        let n = days[&s.id];
        let gone_project = s.kind == Kind::Managed
            && matches!(s.scope(), Scope::Project(p) if !projects.contains(&p));
        let reason = if gone_project {
            "project_removed"
        } else if n >= archive_days {
            "unused"
        } else {
            ""
        };
        let change = |action: &str, reason: Option<&str>, to: Option<String>| Change {
            skill_id: s.id,
            name: s.name.clone(),
            kind: s.kind,
            action: action.into(),
            days: n,
            reason: reason.map(Into::into),
            to,
            into: None,
        };
        if !reason.is_empty() && movable(s) {
            let to = stash_target(&core.data_dir, s, now)?;
            let summary = match reason {
                "project_removed" => format!("its project was removed; moved to {}", to.display()),
                _ => format!(
                    "not read for {n} days with tasks; moved to {}",
                    to.display()
                ),
            };
            let put = PutAway {
                // The row says its scope is gone (design-crate-split 6.3); the report keeps the app's word.
                reason: match reason {
                    "project_removed" => "scope_removed",
                    r => r,
                },
                summary: &summary,
                to: &to,
                group: &report.group_id,
                into: None,
            };
            if !dry_run && let Err(e) = archive(core, s, &put) {
                report.failed.push(Failed {
                    skill_id: s.id,
                    name: s.name.clone(),
                    error: format!("{e:#}"),
                });
                continue;
            }
            report.changes.push(change(
                "archived",
                Some(reason),
                Some(to.to_string_lossy().into_owned()),
            ));
        } else if n >= stale_days && s.state == "active" {
            if !dry_run {
                mark_stale(core, s, n, archive_days, &report.group_id)?;
            }
            report.changes.push(change("stale", None, None));
        }
    }
    if !dry_run {
        st.first_at = first_at;
        st.last_at = Some(now);
        st.last = Some(report.clone());
        core.db.set_setting(STATUS_KEY, &st)?;
    }
    Ok(report)
}

fn insert_event(
    c: &Connection,
    s: &Skill,
    action: &str,
    actor: &str,
    group: Option<&str>,
    summary: &str,
) -> rusqlite::Result<usize> {
    c.execute(
        "INSERT INTO skill_events (ts, skill_id, name, action, actor, group_id, summary, opened_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, CASE ?5 WHEN 'user' THEN ?1 END)",
        params![now_ms(), s.id, s.name, action, actor, group, summary],
    )
}

/// Stale stays in the list; the history gets one line, so the user can see it coming (8.4).
fn mark_stale(
    core: &Core,
    s: &Skill,
    days: i64,
    archive_days: i64,
    group: &str,
) -> anyhow::Result<()> {
    let summary = if movable(s) {
        format!("not read for {days} days with tasks; put away at {archive_days}")
    } else {
        format!("not read for {days} days with tasks; not put away automatically")
    };
    core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE skills SET state = 'stale' WHERE id = ?1 AND state = 'active'",
            [s.id],
        )?;
        insert_event(&tx, s, "stale", "curator", Some(group), &summary)?;
        tx.commit()?;
        Ok(())
    })
}

/// How a skill is put away: why (`archive_reason`), the history line, where to, the pass's group, and the skill it
/// was merged into (the line is then `merged`, 8.3).
struct PutAway<'a> {
    reason: &'a str,
    summary: &'a str,
    to: &'a Path,
    group: &'a str,
    into: Option<&'a Skill>,
}

/// Moves the directory as it is to `to` (8.4): the row first, then the rename, and the row goes back if the
/// rename fails. The row's `dir` follows the directory; `origin_dir` keeps where it was. A merged skill hands
/// its name (as an old name, 7.8) and its read count to the skill it was merged into.
// ponytail: rename only. The stash shares the data directory's volume with every skill moved here (links are
// not moved), so the copy-and-verify path for another volume is not written.
fn archive(core: &Core, s: &Skill, put: &PutAway) -> anyhow::Result<()> {
    let from = PathBuf::from(&s.dir);
    let to = put.to;
    ensure!(
        !is_link(&from),
        "`{}` is a link; links are not moved",
        s.name
    );
    ensure!(from.is_dir(), "{} is not there", from.display());
    std::fs::create_dir_all(to.parent().expect("a stash path has a parent"))?;
    core.db.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE skills SET state = 'archived', archived_at = ?2, archive_reason = ?3, origin_dir = dir,
               stash_dir = ?4, dir = ?4, merged_into = ?5
             WHERE id = ?1 AND state != 'archived'",
            params![
                s.id,
                now_ms(),
                put.reason,
                to.to_string_lossy(),
                put.into.map(|i| i.id)
            ],
        )?;
        let action = if let Some(into) = put.into {
            tx.execute(
                "UPDATE skills SET read_count = read_count + ?2,
                   last_read_at = NULLIF(MAX(COALESCE(last_read_at, 0), COALESCE(?3, 0)), 0)
                 WHERE id = ?1",
                params![into.id, s.read_count, s.last_read_at],
            )?;
            skills::alias_merged(&tx, into, &s.name)?;
            "merged"
        } else {
            "archived"
        };
        insert_event(&tx, s, action, "curator", Some(put.group), put.summary)?;
        std::fs::rename(&from, to)?;
        if let Err(e) = tx.commit() {
            let _ = std::fs::rename(to, &from);
            return Err(e.into());
        }
        Ok(())
    })
}

/// Puts an archived skill back where it was (8.4): refused while something is at that place (the user made the
/// skill again, say), the parent is made again if it is gone, and the clock starts from now.
pub fn restore(core: &Core, skill_id: i64) -> anyhow::Result<Skill> {
    restore_with(core, skill_id, None)
}

fn restore_with(core: &Core, skill_id: i64, group: Option<&str>) -> anyhow::Result<Skill> {
    let _pass = PASS.lock().unwrap_or_else(|e| e.into_inner());
    let s = core
        .db
        .with(|c| skills::get(c, skill_id))?
        .ok_or_else(|| anyhow!("no skill #{skill_id}"))?;
    ensure!(s.state == "archived", "`{}` is not put away", s.name);
    let origin = PathBuf::from(
        s.origin_dir
            .as_deref()
            .ok_or_else(|| anyhow!("`{}` has no place to go back to", s.name))?,
    );
    let stash = PathBuf::from(&s.dir);
    ensure!(
        stash.is_dir(),
        "`{}` is not in {} any more",
        s.name,
        stash.display()
    );
    if std::fs::symlink_metadata(&origin).is_ok() {
        bail!(
            "{} already exists (made again?); move or remove it, then restore `{}`",
            origin.display(),
            s.name
        );
    }
    std::fs::create_dir_all(origin.parent().expect("a skill directory has a parent"))?;
    let summary = format!("put back to {}", origin.display());
    core.db.with(|c| {
        let tx = c.transaction()?;
        // A merged skill takes back what it handed over: its name and its reads (8.3).
        if let Some(into) = s.merged_into {
            tx.execute(
                "DELETE FROM skill_aliases WHERE skill_id = ?1 AND alias = ?2 AND reason = 'merged'",
                params![into, s.name],
            )?;
            tx.execute(
                "UPDATE skills SET read_count = MAX(read_count - ?2, 0) WHERE id = ?1",
                params![into, s.read_count],
            )?;
        }
        tx.execute(
            "UPDATE skills SET state = 'active', archived_at = NULL, archive_reason = NULL, origin_dir = NULL,
               stash_dir = NULL, dir = ?2, missing_at = NULL, merged_into = NULL
             WHERE id = ?1",
            params![s.id, origin.to_string_lossy()],
        )?;
        insert_event(&tx, &s, "restored", "user", group, &summary)?;
        std::fs::rename(&stash, &origin)?;
        if let Err(e) = tx.commit() {
            let _ = std::fs::rename(&origin, &stash);
            return Err(e.into());
        }
        Ok(())
    })?;
    // The per-skill stash folder is left empty; an empty folder is not worth keeping.
    if let Some(parent) = stash.parent()
        && parent.starts_with(core.data_dir.join("skills-stash"))
    {
        let _ = std::fs::remove_dir(parent);
    }
    skills::sync(core)?;
    core.db
        .with(|c| skills::get(c, skill_id))?
        .ok_or_else(|| anyhow!("the skill is gone"))
}

/// Restores every skill one pass put away (`group_id` of its history lines) that is still put away. Returns
/// the names it could not restore, with why.
pub fn restore_group(core: &Core, group_id: &str) -> anyhow::Result<Vec<Failed>> {
    let ids: Vec<i64> = core.db.with(|c| {
        Ok(c.prepare(
            "SELECT DISTINCT e.skill_id FROM skill_events e JOIN skills s ON s.id = e.skill_id
             WHERE e.group_id = ?1 AND e.action IN ('archived', 'merged') AND s.state = 'archived'",
        )?
        .query_map([group_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
    })?;
    let mut failed = Vec::new();
    for id in ids {
        if let Err(e) = restore_with(core, id, Some(group_id)) {
            let name = core
                .db
                .with(|c| skills::get(c, id))?
                .map(|s| s.name)
                .unwrap_or_default();
            failed.push(Failed {
                skill_id: id,
                name,
                error: format!("{e:#}"),
            });
        }
    }
    Ok(failed)
}

/// The skill an `archived` history line is about, when it is still put away (the line can be undone).
pub fn archived_line(c: &Connection, event_id: i64) -> anyhow::Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT s.id FROM skill_events e JOIN skills s ON s.id = e.skill_id
         WHERE e.id = ?1 AND e.action = 'archived' AND s.state = 'archived'",
        [event_id],
        |r| r.get(0),
    )
    .optional()?)
}

pub mod merge;

#[cfg(test)]
mod tests;
