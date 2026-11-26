//! The history of changes and undoing them (design-skills 7.5 and 10.1). Every write to a skill first saves the
//! file as it was under `<data>/skill-versions/<skill id>/<event id>/<path>` and leaves a `skill_events` row, so
//! the user can put the old text back; a move (archiving, renaming) leaves the directory it came from. Undoing is
//! itself a change, so it is saved and can be undone. The history is the only place automatic changes are told
//! (K11): nothing here notifies.

use anyhow::{anyhow, bail, ensure};
use rusqlite::{Connection, params};
use serde::Serialize;

use super::*;

/// Versions kept per skill: the newest ones, plus the oldest (the skill as it was before the first write).
const KEEP_VERSIONS: usize = 10;
/// Lines the history screen loads at once.
pub const FEED_LIMIT: usize = 500;

pub fn versions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skill-versions")
}

/// Where the text a write left is kept beside the text it replaced, so the change can be shown after the file
/// moved on (10.2: every change keeps its diff).
fn after_path(data_dir: &Path, skill_id: i64, event: i64, rel: &str) -> PathBuf {
    versions_dir(data_dir)
        .join(skill_id.to_string())
        .join(event.to_string())
        .join(".after")
        .join(rel)
}

/// Best effort: a lost copy only costs the diff, never the write.
fn keep_after(data_dir: &Path, skill_id: i64, event: i64, rel: &str, text: &str) {
    let path = after_path(data_dir, skill_id, event, rel);
    let _ = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, text));
}

/// A file as it is now: its text, or None when there is none.
fn read_now(path: &Path) -> anyhow::Result<Option<String>> {
    ensure!(
        !write::is_link(path),
        "{} is a link; links are not written",
        path.display()
    );
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow!("cannot read {}: {e}", path.display())),
    }
}

fn hash_of(text: Option<&str>) -> String {
    text.map(|t| sha256_hex(t.as_bytes())).unwrap_or_default()
}

/// `skill_events.actor` for the bot calling (`Some(bot id)`) or the user at the settings screen (None).
pub(super) fn actor_str(actor: Option<i64>) -> &'static str {
    if actor.is_some() { "bot" } else { "user" }
}

/// What a history line carries beyond the action: who, the task it came from, the group it is undone with and
/// the directory a move took the skill from.
#[derive(Debug, Clone)]
pub struct Origin {
    /// review, curator, user or bot.
    pub actor: &'static str,
    pub task_id: Option<i64>,
    pub group_id: Option<String>,
    pub moved_from: Option<String>,
}

impl Origin {
    pub fn user() -> Self {
        Self::of(None)
    }

    /// The bot `actor` (its id), or the user for None.
    pub fn of(actor: Option<i64>) -> Self {
        Self {
            actor: actor_str(actor),
            task_id: None,
            group_id: None,
            moved_from: None,
        }
    }

    /// The writer of the write path (`write.rs`): the user, a bot, or a task's review with that task.
    pub fn by(actor: Actor) -> Self {
        Self {
            actor: actor.as_str(),
            task_id: actor.task(),
            group_id: None,
            moved_from: None,
        }
    }

    fn in_group(mut self, group: Option<String>) -> Self {
        self.group_id = group;
        self
    }
}

fn insert_event(
    conn: &Connection,
    skill: &Skill,
    action: &str,
    origin: &Origin,
    summary: &str,
) -> anyhow::Result<i64> {
    let now = now_ms();
    // What the user did here is not news to them: only the other lines wait to be opened. Nobody here made an
    // outside edit (it is filed under the user), so it waits too.
    let opened = (origin.actor == "user" && action != "external_changed").then_some(now);
    conn.execute(
        "INSERT INTO skill_events (ts, skill_id, name, action, actor, task_id, group_id, moved_from, opened_at, summary)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            now,
            skill.id,
            skill.name,
            action,
            origin.actor,
            origin.task_id,
            origin.group_id,
            origin.moved_from,
            opened,
            summary
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// A line in the history for something that is not a file write (a move, "soon archived").
pub fn record(
    core: &Core,
    skill: &Skill,
    action: &str,
    origin: &Origin,
    summary: &str,
) -> anyhow::Result<i64> {
    core.db
        .with(|c| insert_event(c, skill, action, origin, summary))
}

/// Records a skill made new: its `SKILL.md` did not exist before.
pub(super) fn record_created(
    core: &Core,
    skill: &Skill,
    actor: Actor,
    text: &str,
    summary: &str,
) -> anyhow::Result<()> {
    core.db.with(|c| {
        let event = insert_event(c, skill, "created", &Origin::by(actor), summary)?;
        c.execute(
            "INSERT INTO skill_versions (event_id, skill_id, rel_path, existed, hash_after) VALUES (?1, ?2, ?3, 0, ?4)",
            params![event, skill.id, SKILL_FILE, sha256_hex(text.as_bytes())],
        )?;
        keep_after(&core.data_dir, skill.id, event, SKILL_FILE, text);
        Ok(())
    })
}

/// Writes `new` to `rel` of `skill` (None removes the file), saving what is there first. Lock, owner and size
/// checks belong to the caller. A failed save refuses the write; a failed write takes the history line back.
/// So does a file that changed between the read here and the rename (`write::Raced`, 7.6). `path` is the file
/// in the skill's directory, or its copy in a task's worktree for a repository skill (7.7).
#[allow(clippy::too_many_arguments)]
pub(super) fn apply(
    core: &Core,
    skill: &Skill,
    origin: &Origin,
    action: &str,
    rel: &str,
    path: &Path,
    new: Option<&str>,
    summary: &str,
) -> anyhow::Result<()> {
    let old = read_now(path)?;
    // Found changed by someone else since the last scan: say so, and the write works on what is there now.
    // (Against the table's hash now, not the caller's copy of the row, which may be older.)
    // The row's hash is that of the file in the row's directory: a worktree's copy is not measured against it.
    let known = core
        .db
        .with(|c| get(c, skill.id))?
        .filter(|s| Path::new(&s.dir).join(SKILL_FILE) == path)
        .map(|s| s.hash)
        .unwrap_or_default();
    if rel == SKILL_FILE
        && let Some(text) = &old
        && !known.is_empty()
        && hash_of(Some(text)) != known
    {
        record(
            core,
            skill,
            "external_changed",
            &Origin::user(),
            "SKILL.md was changed outside the app",
        )?;
        // Seen now, so it is told once however the write goes on.
        core.db.with(|c| {
            Ok(c.execute(
                "UPDATE skills SET hash = ?2 WHERE id = ?1",
                params![skill.id, hash_of(Some(text))],
            )?)
        })?;
    }
    let stored = core.db.with(|c| {
        let event = insert_event(c, skill, action, origin, summary)?;
        let stored_path = match &old {
            None => None,
            Some(text) => {
                let target = versions_dir(&core.data_dir)
                    .join(skill.id.to_string())
                    .join(event.to_string())
                    .join(rel);
                let saved = target
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::write(&target, text));
                if let Err(e) = saved {
                    c.execute("DELETE FROM skill_events WHERE id = ?1", [event])?;
                    bail!("the old version could not be saved, so nothing was written: {e}");
                }
                Some(dir_str(&target))
            }
        };
        c.execute(
            "INSERT INTO skill_versions (event_id, skill_id, rel_path, existed, hash_before, hash_after, stored_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                event,
                skill.id,
                rel,
                old.is_some(),
                hash_of(old.as_deref()),
                hash_of(new),
                stored_path
            ],
        )?;
        Ok(event)
    })?;
    let done = match new {
        Some(text) => (|| {
            let parent = path.parent().expect("a file path has a parent");
            ensure!(
                !write::is_link(parent),
                "{} is a link; links are not written",
                parent.display()
            );
            std::fs::create_dir_all(parent)?;
            write::replace_atomic(path, text, Some(old.as_deref()))
        })(),
        None if old.is_some() => write::check_still(path, old.as_deref())
            .and_then(|()| std::fs::remove_file(path).map_err(Into::into)),
        None => Ok(()),
    };
    if let Err(e) = done {
        core.db
            .with(|c| Ok(c.execute("DELETE FROM skill_events WHERE id = ?1", [stored])?))?;
        let _ = std::fs::remove_dir_all(
            versions_dir(&core.data_dir)
                .join(skill.id.to_string())
                .join(stored.to_string()),
        );
        return Err(e);
    }
    if let Some(text) = new {
        keep_after(&core.data_dir, skill.id, stored, rel, text);
    }
    prune(core, skill.id)
}

/// Keeps the newest versions and the oldest one; the history lines stay, only the saved text goes.
fn prune(core: &Core, skill_id: i64) -> anyhow::Result<()> {
    let drop: Vec<(i64, Option<String>, i64, String)> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, stored_path, event_id, rel_path FROM skill_versions WHERE skill_id = ?1
             ORDER BY event_id DESC, id DESC",
        )?;
        let rows = st
            .query_map([skill_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let n = rows.len();
        Ok(rows
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i >= KEEP_VERSIONS && *i + 1 < n)
            .map(|(_, r)| r)
            .collect())
    })?;
    for (id, path, event, rel) in drop {
        if let Some(p) = path {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(after_path(&core.data_dir, skill_id, event, &rel));
        core.db
            .with(|c| Ok(c.execute("DELETE FROM skill_versions WHERE id = ?1", [id])?))?;
    }
    Ok(())
}

/// One line of the history, for the settings screen.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub ts: i64,
    pub skill_id: i64,
    /// The skill's name at the time of the change (before it, for `renamed`).
    pub name: String,
    /// Its name now, when it differs.
    pub name_now: Option<String>,
    /// Where the skill comes from: repo, bot, shared, external, managed.
    pub kind: Kind,
    pub scope_kind: String,
    pub scope_id: Option<i64>,
    pub action: String,
    pub actor: String,
    pub task_id: Option<i64>,
    pub group_id: Option<String>,
    pub summary: String,
    /// Not opened by the user yet.
    pub unread: bool,
    /// The files this write changed (from the skill directory).
    pub files: Vec<String>,
    /// A move: the directory the skill was in before.
    pub moved_from: Option<String>,
    /// An archived skill: where it is kept now.
    pub kept_in: Option<String>,
    /// "Undo this change" can put it back now.
    pub revertable: bool,
    /// A file is different now from what this write left (changed again since): undoing needs a confirmation.
    pub changed_since: bool,
}

struct Version {
    rel: String,
    existed: bool,
    hash_after: String,
    stored: Option<String>,
}

fn versions_of(conn: &Connection, event: i64) -> anyhow::Result<Vec<Version>> {
    let mut st = conn.prepare(
        "SELECT rel_path, existed, hash_after, stored_path FROM skill_versions WHERE event_id = ?1 ORDER BY id",
    )?;
    let rows = st.query_map([event], |r| {
        Ok(Version {
            rel: r.get(0)?,
            existed: r.get(1)?,
            hash_after: r.get(2)?,
            stored: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn kept(v: &Version) -> bool {
    !v.existed || v.stored.as_ref().is_some_and(|p| Path::new(p).is_file())
}

/// The path of a written file of `skill`.
fn file_path(skill: &Skill, rel: &str) -> anyhow::Result<PathBuf> {
    file_in(Path::new(&skill.dir), rel)
}

/// The path of a written file of the skill directory `dir`.
fn file_in(dir: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    if rel == SKILL_FILE {
        Ok(dir.join(SKILL_FILE))
    } else {
        write::reference_in(dir, rel)
    }
}

/// The skill is on disk where its row says, in a place an undo may write (a repository skill is undone by a
/// task, 7.7: `repo_undo`).
fn on_disk(skill: &Skill) -> bool {
    skill.kind != Kind::Repo
        && skill.missing_at.is_none()
        && skill.state != "archived"
        && !write::is_link(Path::new(&skill.dir))
}

/// Whether the task a repository skill's line came from has been integrated; None when the task is gone.
fn task_merged(conn: &Connection, task_id: Option<i64>) -> anyhow::Result<Option<bool>> {
    let Some(id) = task_id else { return Ok(None) };
    Ok(conn
        .query_row(
            "SELECT merge_state = 'merged' FROM tasks WHERE id = ?1 AND project_id IS NOT NULL",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Where the files a line wrote are now: the skill's directory, or, for a repository skill (written in a task's
/// worktree, 7.7), the main checkout once that task is integrated and the worktree before. None when there is
/// no such place to look at (archived, missing, the worktree cleaned up).
fn live_dir(conn: &Connection, skill: &Skill, row: &Row) -> anyhow::Result<Option<PathBuf>> {
    if skill.kind != Kind::Repo {
        return Ok(on_disk(skill).then(|| PathBuf::from(&skill.dir)));
    }
    Ok(match task_merged(conn, row.task_id)? {
        Some(true) => skill
            .missing_at
            .is_none()
            .then(|| PathBuf::from(&skill.dir)),
        Some(false) => task_tree(conn, row.task_id.unwrap_or_default())?
            .and_then(|t| t.dir_of(skill))
            .filter(|d| d.is_dir()),
        None => None,
    })
}

/// A row of `skill_events` as stored.
struct Row {
    id: i64,
    ts: i64,
    skill_id: i64,
    name: String,
    action: String,
    actor: String,
    task_id: Option<i64>,
    group_id: Option<String>,
    moved_from: Option<String>,
    opened_at: Option<i64>,
    summary: String,
}

const ROW_COLUMNS: &str =
    "id, ts, skill_id, name, action, actor, task_id, group_id, moved_from, opened_at, summary";

fn row_of(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        ts: r.get(1)?,
        skill_id: r.get(2)?,
        name: r.get(3)?,
        action: r.get(4)?,
        actor: r.get(5)?,
        task_id: r.get(6)?,
        group_id: r.get(7)?,
        moved_from: r.get(8)?,
        opened_at: r.get(9)?,
        summary: r.get(10)?,
    })
}

fn event_row(conn: &Connection, id: i64) -> anyhow::Result<Row> {
    conn.query_row(
        &format!("SELECT {ROW_COLUMNS} FROM skill_events WHERE id = ?1"),
        [id],
        row_of,
    )
    .optional()?
    .ok_or_else(|| anyhow!("no history line #{id}"))
}

/// How a line is undone.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Undo {
    /// Put the saved files back.
    Files,
    /// Bring an archived skill back from where it is kept (archived, merged, a created skill taken out).
    Restore,
    /// Move the directory back and put the saved `SKILL.md` back (7.8).
    Rename,
}

fn undo_kind(row: &Row, versions: &[Version]) -> Option<Undo> {
    match row.action.as_str() {
        "archived" | "merged" => Some(Undo::Restore),
        "reverted" if versions.is_empty() && row.moved_from.is_some() => Some(Undo::Restore),
        "renamed" => Some(Undo::Rename),
        "created" | "patched" | "reverted" => Some(Undo::Files),
        _ => None,
    }
}

fn changed_since(dir: &Path, versions: &[Version]) -> bool {
    versions.iter().any(|v| {
        let now = file_in(dir, &v.rel)
            .ok()
            .and_then(|p| read_now(&p).ok().flatten());
        hash_of(now.as_deref()) != v.hash_after
    })
}

fn revertable(conn: &Connection, row: &Row, skill: &Skill, versions: &[Version]) -> bool {
    if skill.kind == Kind::Repo {
        // Undone by a task (7.7), once: the line that hands it over carries this line's undo group.
        let handed: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM skill_events WHERE skill_id = ?1 AND group_id = ?2)",
                params![skill.id, format!("undo-{}", row.id)],
                |r| r.get(0),
            )
            .unwrap_or(true);
        return row.action == "patched"
            && !handed
            && !versions.is_empty()
            && versions.iter().all(kept)
            && task_merged(conn, row.task_id).ok().flatten().is_some();
    }
    match undo_kind(row, versions) {
        None => false,
        // While archived, the row's `dir` is where the skill is kept (`skills_curate`).
        Some(Undo::Restore) => {
            skill.state == "archived"
                && skill.origin_dir.is_some()
                && Path::new(&skill.dir).is_dir()
        }
        Some(Undo::Files) => on_disk(skill) && !versions.is_empty() && versions.iter().all(kept),
        Some(Undo::Rename) => {
            on_disk(skill)
                && row.moved_from.is_some()
                && !versions.is_empty()
                && versions.iter().all(kept)
        }
    }
}

/// The history, newest first: every skill's (`skill_id` None) or one skill's, up to `limit` lines.
pub fn feed(core: &Core, skill_id: Option<i64>, limit: usize) -> anyhow::Result<Vec<Event>> {
    core.db.with(|c| {
        let skills: HashMap<i64, Skill> = list(c)?.into_iter().map(|s| (s.id, s)).collect();
        let mut st = c.prepare(&format!(
            "SELECT {ROW_COLUMNS} FROM skill_events WHERE ?1 IS NULL OR skill_id = ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = st
            .query_map(params![skill_id, limit as i64], row_of)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(skill) = skills.get(&row.skill_id) else {
                continue;
            };
            let versions = versions_of(c, row.id)?;
            let changed = !versions.is_empty()
                && live_dir(c, skill, &row)?.is_some_and(|d| changed_since(&d, &versions));
            out.push(Event {
                id: row.id,
                ts: row.ts,
                skill_id: row.skill_id,
                name_now: (skill.name != row.name).then(|| skill.name.clone()),
                kind: skill.kind,
                scope_kind: skill.scope_kind.clone(),
                scope_id: skill.scope_id,
                revertable: revertable(c, &row, skill, &versions),
                files: versions.iter().map(|v| v.rel.clone()).collect(),
                changed_since: changed,
                kept_in: (skill.state == "archived").then(|| skill.dir.clone()),
                name: row.name,
                action: row.action,
                actor: row.actor,
                task_id: row.task_id,
                group_id: row.group_id,
                summary: row.summary,
                unread: row.opened_at.is_none(),
                moved_from: row.moved_from,
            });
        }
        Ok(out)
    })
}

/// The history of one skill, newest first.
pub fn events(core: &Core, skill_id: i64) -> anyhow::Result<Vec<Event>> {
    feed(core, Some(skill_id), usize::MAX)
}

/// The user opened a line: it loses its "not seen yet" mark.
pub fn open_event(core: &Core, event_id: i64) -> anyhow::Result<()> {
    core.db.with(|c| {
        c.execute(
            "UPDATE skill_events SET opened_at = ?2 WHERE id = ?1 AND opened_at IS NULL",
            params![event_id, now_ms()],
        )?;
        Ok(())
    })
}

/// What one write did to one file, as unified diffs.
#[derive(Debug, Clone, Serialize)]
pub struct FileDiff {
    pub rel: String,
    /// The change itself (before to after); None when the text the write left is no longer known.
    pub change: Option<String>,
    /// The file changed again since: what this write left to what is there now. None = unchanged since.
    pub since: Option<String>,
}

fn unified(a: &str, b: &str, from: &str, to: &str) -> String {
    similar::TextDiff::from_lines(a, b)
        .unified_diff()
        .context_radius(3)
        .header(from, to)
        .to_string()
}

/// The text a write left in `rel`: its kept copy, the file now if it is still that, else the next saved version.
fn text_after(
    data_dir: &Path,
    conn: &Connection,
    skill: &Skill,
    event: i64,
    v: &Version,
    now: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if v.hash_after.is_empty() {
        return Ok(Some(String::new()));
    }
    if let Ok(text) = std::fs::read_to_string(after_path(data_dir, skill.id, event, &v.rel)) {
        return Ok(Some(text));
    }
    if hash_of(now) == v.hash_after {
        return Ok(now.map(str::to_string));
    }
    let next: Option<String> = conn
        .query_row(
            "SELECT stored_path FROM skill_versions WHERE skill_id = ?1 AND rel_path = ?2 AND event_id > ?3
               AND hash_before = ?4 AND stored_path IS NOT NULL ORDER BY event_id LIMIT 1",
            params![skill.id, v.rel, event, v.hash_after],
            |r| r.get(0),
        )
        .optional()?;
    Ok(next.and_then(|p| std::fs::read_to_string(p).ok()))
}

/// The diffs of one history line, one per file it wrote (none for a move or a note).
pub fn diff(core: &Core, event_id: i64) -> anyhow::Result<Vec<FileDiff>> {
    core.db.with(|c| {
        let row = event_row(c, event_id)?;
        let skill = get(c, row.skill_id)?.ok_or_else(|| anyhow!("the skill is gone"))?;
        let mut out = Vec::new();
        for v in versions_of(c, event_id)? {
            let before = match (&v.stored, v.existed) {
                (Some(p), true) => std::fs::read_to_string(p).ok(),
                (_, true) => None,
                (_, false) => Some(String::new()),
            };
            let live = live_dir(c, &skill, &row)?;
            let now = live
                .as_deref()
                .and_then(|d| file_in(d, &v.rel).ok())
                .and_then(|p| read_now(&p).ok().flatten());
            let after = text_after(&core.data_dir, c, &skill, event_id, &v, now.as_deref())?;
            let change = before
                .zip(after.clone())
                .map(|(b, a)| unified(&b, &a, "before", "after"));
            let since = (live.is_some() && hash_of(now.as_deref()) != v.hash_after).then(|| {
                unified(
                    after.as_deref().unwrap_or(""),
                    now.as_deref().unwrap_or(""),
                    "after this change",
                    "now",
                )
            });
            out.push(FileDiff {
                rel: v.rel,
                change,
                since,
            });
        }
        Ok(out)
    })
}

/// Puts back what a change did. `force` is the user's confirmation when the files were changed again after
/// that change; what is there now is saved first either way, so undoing can be undone. Allowed for a locked
/// skill (the lock stops only automatic writes). A rename is undone with the rest of its group (7.8); an
/// archived skill comes back from where it is kept (8.4); undoing the creation of a skill archives it.
pub fn revert(core: &Core, event_id: i64, force: bool) -> anyhow::Result<Skill> {
    let row = core.db.with(|c| event_row(c, event_id))?;
    if row.action == "renamed"
        && let Some(group) = &row.group_id
    {
        revert_group(core, group, force)?;
        return core
            .db
            .with(|c| get(c, row.skill_id))?
            .ok_or_else(|| anyhow!("the skill is gone"));
    }
    revert_one(core, &row, force, Some(format!("undo-{event_id}")))
}

/// Puts back every change of a group (one curator round, one rename), newest first. Lines that are not changes
/// (soon archived, outside edits) are passed over. With a file changed since and no `force`, nothing is undone.
pub fn revert_group(core: &Core, group_id: &str, force: bool) -> anyhow::Result<()> {
    let rows: Vec<Row> = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT {ROW_COLUMNS} FROM skill_events WHERE group_id = ?1 ORDER BY id DESC"
        ))?;
        let rows = st
            .query_map([group_id], row_of)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })?;
    let mut todo = Vec::new();
    for row in rows {
        let (skill, versions) = core.db.with(|c| {
            Ok((
                get(c, row.skill_id)?.ok_or_else(|| anyhow!("the skill is gone"))?,
                versions_of(c, row.id)?,
            ))
        })?;
        if undo_kind(&row, &versions).is_none() {
            continue;
        }
        ensure!(
            core.db
                .with(|c| Ok(revertable(c, &row, &skill, &versions)))?,
            "`{}` ({}) can no longer be undone, so nothing of this group was undone",
            row.name,
            row.action
        );
        ensure!(
            force || versions.is_empty() || !changed_since(Path::new(&skill.dir), &versions),
            "`{}` was changed after this group; undoing needs the user's confirmation",
            row.name
        );
        todo.push(row);
    }
    ensure!(!todo.is_empty(), "nothing in this group can be undone");
    let undo_group = Some(format!("undo-{group_id}"));
    for row in todo {
        revert_one(core, &row, true, undo_group.clone())?;
    }
    Ok(())
}

fn revert_one(core: &Core, row: &Row, force: bool, group: Option<String>) -> anyhow::Result<Skill> {
    let skill = core
        .db
        .with(|c| get(c, row.skill_id))?
        .ok_or_else(|| anyhow!("the skill is gone"))?;
    let versions = core.db.with(|c| versions_of(c, row.id))?;
    let kind = undo_kind(row, &versions)
        .ok_or_else(|| anyhow!("a `{}` line is not a change to undo", row.action))?;
    let origin = Origin::user().in_group(group);
    if kind == Undo::Restore {
        ensure!(
            core.db
                .with(|c| Ok(revertable(c, row, &skill, &versions)))?,
            "`{}` is not kept aside any more",
            skill.name
        );
        return crate::skills_curate::restore(core, skill.id);
    }
    ensure!(
        skill.kind != Kind::Repo,
        "a repository skill is undone by a task in its worktree (`tasks::revert_skill_event`)"
    );
    ensure!(
        skill.missing_at.is_none() && skill.state != "archived",
        "`{}` is not on disk any more",
        skill.name
    );
    let dir = PathBuf::from(&skill.dir);
    ensure!(
        !write::is_link(&dir),
        "`{}` is a link; links are not written",
        skill.name
    );
    ensure!(
        !versions.is_empty() && versions.iter().all(kept),
        "the old text of this change is no longer kept"
    );
    for v in &versions {
        let now = read_now(&file_path(&skill, &v.rel)?)?;
        if hash_of(now.as_deref()) != v.hash_after {
            ensure!(
                force,
                "`{}` was changed after this write; undoing needs the user's confirmation",
                v.rel
            );
        }
    }
    if row.action == "created" {
        return stash::stash(
            core,
            &skill,
            "user",
            "reverted",
            &origin,
            &format!("undid the creation of {}", skill.name),
        );
    }
    // A rename is undone as a rename back: the line has the directory it leaves and the text it replaces, so
    // it can be undone in turn.
    let (target, action, origin) = if kind == Undo::Rename {
        let moved = move_back(core, &skill, row)?;
        let origin = Origin {
            moved_from: Some(skill.dir.clone()),
            ..origin
        };
        (moved, "renamed", origin)
    } else {
        (skill.clone(), "reverted", origin)
    };
    for v in &versions {
        let old = match (&v.stored, v.existed) {
            (Some(p), true) => Some(std::fs::read_to_string(p)?),
            _ => None,
        };
        // The line is written under the name the skill had before this undo.
        apply(
            core,
            &skill,
            &origin,
            action,
            &v.rel,
            &file_path(&target, &v.rel)?,
            old.as_deref(),
            &format!("undid change #{} to {}", row.id, v.rel),
        )?;
    }
    write::changed(core, Path::new(&target.dir))
}

/// Undoing a rename, first half: the directory goes back where it was and the row follows it (the caller puts
/// the saved `SKILL.md` with the old name back, as a file).
fn move_back(core: &Core, skill: &Skill, row: &Row) -> anyhow::Result<Skill> {
    let from = row
        .moved_from
        .as_deref()
        .ok_or_else(|| anyhow!("the rename did not note where the skill was"))?;
    ensure!(
        !Path::new(from).exists(),
        "{from} is taken by something else now; move or remove it first, then undo"
    );
    std::fs::rename(&skill.dir, from)?;
    core.db.with(|c| {
        c.execute(
            "UPDATE skills SET dir = ?2, name = ?3 WHERE id = ?1",
            params![skill.id, from, row.name],
        )?;
        // The name it had until now becomes the old one; the name it has again is no alias any more (7.8).
        rename::alias_swap(c, skill, &row.name)?;
        get(c, skill.id)?.ok_or_else(|| anyhow!("the skill is gone"))
    })
}

/// One file the undo of a repository skill's change puts back.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoFile {
    /// From the repository root.
    pub path: String,
    /// The saved text to copy there; None = the write made the file, so it is removed.
    pub stored: Option<String>,
}

/// What undoing a review's change to a repository skill takes (7.7): the change lives in a task's branch or,
/// once integrated, in the default branch, and neither is written from here. A task does it.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoUndo {
    pub skill: Skill,
    pub project: i64,
    /// The task whose review made the change.
    pub task_id: i64,
    /// That task is integrated: the undo is a new task. Otherwise the task itself undoes it on its branch.
    pub merged: bool,
    pub files: Vec<RepoFile>,
}

/// The undo of history line `event_id` when it is a change to a repository skill; None for any other line
/// (`revert` undoes those). `force` as in `revert`: the user's confirmation when the files changed again since.
pub fn repo_undo(core: &Core, event_id: i64, force: bool) -> anyhow::Result<Option<RepoUndo>> {
    core.db.with(|c| {
        let row = event_row(c, event_id)?;
        let skill = get(c, row.skill_id)?.ok_or_else(|| anyhow!("the skill is gone"))?;
        if skill.kind != Kind::Repo {
            return Ok(None);
        }
        let versions = versions_of(c, row.id)?;
        ensure!(
            revertable(c, &row, &skill, &versions),
            "this change to `{}` can no longer be undone",
            skill.name
        );
        let (Scope::Project(project), Some(task_id)) = (skill.scope(), row.task_id) else {
            bail!("the change did not come from a task of a project");
        };
        let merged = task_merged(c, Some(task_id))?.unwrap_or(false);
        if let Some(dir) = live_dir(c, &skill, &row)? {
            ensure!(
                force || !changed_since(&dir, &versions),
                "`{}` was changed after this write; undoing needs the user's confirmation",
                skill.name
            );
        }
        let repo: String =
            c.query_row("SELECT path FROM projects WHERE id = ?1", [project], |r| {
                r.get(0)
            })?;
        let rel_dir = Path::new(&skill.dir)
            .strip_prefix(&repo)
            .map_err(|_| anyhow!("`{}` is not inside its repository", skill.name))?;
        let files = versions
            .iter()
            .map(|v| RepoFile {
                path: dir_str(&rel_dir.join(&v.rel)),
                stored: v.stored.clone().filter(|_| v.existed),
            })
            .collect();
        Ok(Some(RepoUndo {
            skill,
            project,
            task_id,
            merged,
            files,
        }))
    })
}

/// The history line for a repository skill's undo handed to task `by` (`tasks::revert_skill_event`). It carries
/// the undo group of line `event_id`, which is how that line is known to be undone already.
pub fn record_repo_undo(
    core: &Core,
    undo: &RepoUndo,
    event_id: i64,
    by: i64,
) -> anyhow::Result<()> {
    let origin = Origin {
        task_id: Some(by),
        ..Origin::user().in_group(Some(format!("undo-{event_id}")))
    };
    record(
        core,
        &undo.skill,
        "reverted",
        &origin,
        &format!("undoing change #{event_id} was handed to task #{by}"),
    )?;
    Ok(())
}

/// The files of repository skills the review of task `task_id` wrote, as (skill name, path from the repository
/// root): what the harness commits to the task's branch after the review, leaves out of the task's scope check
/// and names at the end of a pull request's body (7.7).
pub fn review_files(core: &Core, task_id: i64) -> anyhow::Result<Vec<(String, String)>> {
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT DISTINCT s.name, s.dir, v.rel_path, p.path
               FROM skill_events e
               JOIN skill_versions v ON v.event_id = e.id
               JOIN skills s ON s.id = e.skill_id
               JOIN projects p ON p.id = s.scope_id
              WHERE e.task_id = ?1 AND e.actor = 'review' AND s.kind = 'repo' AND s.scope_kind = 'project'
              ORDER BY s.name, v.rel_path",
        )?;
        let rows = st
            .query_map([task_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(name, dir, rel, repo)| {
                let dir = Path::new(&dir).strip_prefix(&repo).ok()?.join(rel);
                Some((name, dir_str(&dir)))
            })
            .collect())
    })
}
