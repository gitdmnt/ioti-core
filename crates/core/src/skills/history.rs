//! The history of writes and undoing them (design-skills 7.5). Every write to a bot's own or a global skill first
//! saves the file as it was under `<data>/skill-versions/<skill id>/<event id>/<path>` and leaves a `skill_events`
//! row, so the user can put the old text back. Undoing is itself a write, so it is saved and can be undone.

use anyhow::{anyhow, bail, ensure};
use rusqlite::{Connection, params};
use serde::Serialize;

use super::*;

/// Versions kept per skill: the newest ones, plus the oldest (the skill as it was before the first write).
const KEEP_VERSIONS: usize = 10;

pub fn versions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skill-versions")
}

/// Where a skill taken out by undoing its creation is put (not a scanned location).
pub fn stash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skills-stash")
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

fn actor_str(actor: Option<i64>) -> &'static str {
    if actor.is_some() { "bot" } else { "user" }
}

fn insert_event(
    conn: &Connection,
    skill: &Skill,
    action: &str,
    actor: Option<i64>,
    summary: &str,
) -> anyhow::Result<i64> {
    conn.execute(
        "INSERT INTO skill_events (ts, skill_id, name, action, actor, summary) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            now_ms(),
            skill.id,
            skill.name,
            action,
            actor_str(actor),
            summary
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// A line in the history for something that is not a file write (moving a skill to the global directory).
pub(super) fn note(
    core: &Core,
    skill: &Skill,
    action: &str,
    actor: Option<i64>,
    summary: &str,
) -> anyhow::Result<()> {
    core.db
        .with(|c| insert_event(c, skill, action, actor, summary))?;
    Ok(())
}

/// Records a skill made new: its `SKILL.md` did not exist before.
pub(super) fn record_created(
    core: &Core,
    skill: &Skill,
    actor: Option<i64>,
    text: &str,
) -> anyhow::Result<()> {
    core.db.with(|c| {
        let event = insert_event(
            c,
            skill,
            "created",
            actor,
            &format!("created {}", skill.name),
        )?;
        c.execute(
            "INSERT INTO skill_versions (event_id, skill_id, rel_path, existed, hash_after) VALUES (?1, ?2, ?3, 0, ?4)",
            params![event, skill.id, SKILL_FILE, sha256_hex(text.as_bytes())],
        )?;
        Ok(())
    })
}

/// Writes `new` to `rel` of `skill` (None removes the file), saving what is there first. Lock, owner and size
/// checks belong to the caller. A failed save refuses the write; a failed write takes the history line back.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply(
    core: &Core,
    skill: &Skill,
    actor: Option<i64>,
    action: &str,
    rel: &str,
    path: &Path,
    new: Option<&str>,
    summary: &str,
) -> anyhow::Result<()> {
    let old = read_now(path)?;
    // Found changed by someone else since the last scan: say so, and the write works on what is there now.
    // (Against the table's hash now, not the caller's copy of the row, which may be older.)
    let known = core
        .db
        .with(|c| get(c, skill.id))?
        .map(|s| s.hash)
        .unwrap_or_default();
    if rel == SKILL_FILE
        && let Some(text) = &old
        && !known.is_empty()
        && hash_of(Some(text)) != known
    {
        note(
            core,
            skill,
            "external_changed",
            None,
            "SKILL.md was changed outside the app",
        )?;
    }
    let stored = core.db.with(|c| {
        let event = insert_event(c, skill, action, actor, summary)?;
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
            write::write_atomic(path, text)
        })(),
        None if old.is_some() => std::fs::remove_file(path).map_err(Into::into),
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
    prune(core, skill.id)
}

/// Keeps the newest versions and the oldest one; the history lines stay, only the saved text goes.
fn prune(core: &Core, skill_id: i64) -> anyhow::Result<()> {
    let drop: Vec<(i64, Option<String>)> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, stored_path FROM skill_versions WHERE skill_id = ?1 ORDER BY event_id DESC, id DESC",
        )?;
        let rows = st
            .query_map([skill_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let n = rows.len();
        Ok(rows
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i >= KEEP_VERSIONS && *i + 1 < n)
            .map(|(_, r)| r)
            .collect())
    })?;
    for (id, path) in drop {
        if let Some(p) = path {
            let _ = std::fs::remove_file(p);
        }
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
    pub name: String,
    pub action: String,
    pub actor: String,
    pub summary: String,
    /// The files this write changed (from the skill directory).
    pub files: Vec<String>,
    /// The old text is still kept, so the write can be undone.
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

/// The history of one skill, newest first.
pub fn events(core: &Core, skill_id: i64) -> anyhow::Result<Vec<Event>> {
    let skill = core.db.with(|c| get(c, skill_id))?;
    core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT id, ts, name, action, actor, summary FROM skill_events WHERE skill_id = ?1 ORDER BY id DESC",
        )?;
        let rows = st
            .query_map([skill_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, ts, name, action, actor, summary) in rows {
            let versions = versions_of(c, id)?;
            let changed_since = skill.as_ref().is_some_and(|s| {
                versions.iter().any(|v| {
                    let now = read_now(&Path::new(&s.dir).join(&v.rel)).ok().flatten();
                    hash_of(now.as_deref()) != v.hash_after
                })
            });
            let restorable =
                action == "archived" && crate::skills_curate::archived_line(c, id)?.is_some();
            out.push(Event {
                id,
                ts,
                skill_id,
                name,
                action,
                actor,
                summary,
                files: versions.iter().map(|v| v.rel.clone()).collect(),
                revertable: restorable || (!versions.is_empty() && versions.iter().all(kept)),
                changed_since,
            });
        }
        Ok(out)
    })
}

/// Puts back what a write changed. `force` is the user's confirmation when the files were changed again after
/// that write; what is there now is saved first either way, so undoing can be undone. Allowed for a locked skill
/// (the lock stops only automatic writes). Undoing the creation of a skill moves its directory to
/// `skills-stash/<skill id>/`; undoing an `archived` line restores the skill (`skills_curate::restore`).
pub fn revert(core: &Core, event_id: i64, force: bool) -> anyhow::Result<Skill> {
    let (skill_id, action) = core
        .db
        .with(|c| {
            Ok(c.query_row(
                "SELECT skill_id, action FROM skill_events WHERE id = ?1",
                [event_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .ok())
        })?
        .ok_or_else(|| anyhow!("no history line #{event_id}"))?;
    if action == "archived" {
        // Undoing a put-away is restoring the skill to where it was (8.4).
        return crate::skills_curate::restore(core, skill_id);
    }
    ensure!(
        matches!(action.as_str(), "created" | "patched" | "reverted"),
        "a `{action}` line is not a change to undo"
    );
    let skill = core
        .db
        .with(|c| get(c, skill_id))?
        .ok_or_else(|| anyhow!("the skill is gone"))?;
    ensure!(
        matches!(skill.kind, Kind::Bot | Kind::Shared),
        "only the global skills and a bot's own skills have an undo"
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
    let versions = core.db.with(|c| versions_of(c, event_id))?;
    ensure!(
        !versions.is_empty() && versions.iter().all(kept),
        "the old text of this change is no longer kept"
    );
    let mut files = Vec::new();
    for v in &versions {
        let path = if v.rel == SKILL_FILE {
            dir.join(SKILL_FILE)
        } else {
            write::reference_path(&skill, &v.rel)?
        };
        let now = read_now(&path)?;
        if hash_of(now.as_deref()) != v.hash_after {
            ensure!(
                force,
                "`{}` was changed after this write; undoing needs the user's confirmation",
                v.rel
            );
        }
        files.push((v, path));
    }
    if action == "created" {
        let to = stash_dir(&core.data_dir).join(skill.id.to_string()).join(
            dir.file_name()
                .ok_or_else(|| anyhow!("bad skill directory"))?,
        );
        ensure!(!to.exists(), "{} already exists", to.display());
        std::fs::create_dir_all(to.parent().expect("a path with a file name has a parent"))?;
        note(
            core,
            &skill,
            "reverted",
            None,
            &format!("took {} out; kept in {}", skill.name, to.display()),
        )?;
        std::fs::rename(&dir, &to)?;
        sync(core)?;
        return core
            .db
            .with(|c| get(c, skill.id))?
            .ok_or_else(|| anyhow!("the skill is gone"));
    }
    for (v, path) in files {
        let old = match (&v.stored, v.existed) {
            (Some(p), true) => Some(std::fs::read_to_string(p)?),
            _ => None,
        };
        apply(
            core,
            &skill,
            None,
            "reverted",
            &v.rel,
            &path,
            old.as_deref(),
            &format!("undid change #{event_id} to {}", v.rel),
        )?;
    }
    write::changed(core, &dir)
}
