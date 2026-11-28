//! Taking out a skill whose creation the user undid, and deleting an archived skill for good (design-skills 8.4
//! and K9). Taking out is archiving as the curator does it (`skills_curate`): the directory moves unchanged to
//! `<data>/skills-stash/<skill id>/<name>/`, the row's `dir` follows it and `origin_dir` keeps where it was, so
//! `restore` brings it back. Only the user deletes for good, from the settings screen.

use anyhow::{anyhow, bail, ensure};
use rusqlite::params;

use super::*;

/// Where archived user skills are kept (not a scanned location).
pub fn stash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skills-stash")
}

/// Moves `skill` aside and marks it archived (`reason`: user, merged...), with a history line `action` (reverted
/// for an undone creation, merged). Checks that are about who may archive (lock, pin, 4.3 rule 9) belong to the
/// caller; a link is never moved.
pub fn stash(
    core: &Core,
    skill: &Skill,
    reason: &str,
    action: &str,
    origin: &Origin,
    summary: &str,
) -> anyhow::Result<Skill> {
    ensure!(
        matches!(skill.kind, Kind::Bot | Kind::Shared | Kind::Managed),
        "only the global skills, a bot's own and the managed ones are kept aside (external and repository skills stay where they are)"
    );
    ensure!(
        skill.missing_at.is_none() && skill.state != "archived",
        "`{}` is not on disk any more",
        skill.name
    );
    let from = PathBuf::from(&skill.dir);
    ensure!(
        !write::is_link(&from),
        "`{}` is a link; links are not moved",
        skill.name
    );
    // A managed skill goes under `skills-managed/.archive/` (6.8), the user's to `skills-stash/<id>/`, as the
    // curator puts them away.
    let to = stash_target(&core.data_dir, skill, now_ms())?;
    std::fs::create_dir_all(to.parent().expect("a path with a file name has a parent"))?;
    // The row first, so a crash between the two leaves a row that says where to look.
    core.db.with(|c| {
        c.execute(
            "UPDATE skills SET state = 'archived', archived_at = ?2, archive_reason = ?3, origin_dir = dir,
               stash_dir = ?4, dir = ?4
             WHERE id = ?1",
            params![skill.id, now_ms(), reason, dir_str(&to)],
        )?;
        Ok(())
    })?;
    if let Err(e) = std::fs::rename(&from, &to) {
        core.db.with(|c| {
            c.execute(
                "UPDATE skills SET state = ?2, archived_at = NULL, archive_reason = NULL, origin_dir = NULL,
                   stash_dir = NULL, dir = ?3
                 WHERE id = ?1",
                params![skill.id, skill.state, skill.dir],
            )?;
            Ok(())
        })?;
        return Err(e.into());
    }
    let row = core
        .db
        .with(|c| get(c, skill.id))?
        .ok_or_else(|| anyhow!("the skill is gone"))?;
    record(
        core,
        &row,
        action,
        &Origin {
            moved_from: Some(skill.dir.clone()),
            ..origin.clone()
        },
        summary,
    )?;
    Ok(row)
}

/// Deletes an archived skill for good (K9; only from the settings screen): its kept directory, its saved
/// versions and its row with the history and read counts. A skill that is not archived is refused.
pub fn purge(core: &Core, id: i64) -> anyhow::Result<()> {
    let skill = core
        .db
        .with(|c| get(c, id))?
        .ok_or_else(|| anyhow!("no skill #{id}"))?;
    ensure!(
        skill.state == "archived",
        "`{}` is not archived; only archived skills are deleted for good",
        skill.name
    );
    // While archived, `dir` is where the skill is kept.
    {
        // Only ever inside the app's data directory: the row's path is not trusted beyond that.
        let kept = Path::new(&skill.dir);
        ensure!(
            kept.starts_with(&core.data_dir) && !write::is_link(kept),
            "{} is not a place the app keeps skills in",
            kept.display()
        );
        if kept.exists() {
            std::fs::remove_dir_all(kept)?;
        }
        if let Some(holder) = kept.parent() {
            let _ = std::fs::remove_dir(holder);
        }
    }
    let versions = versions_dir(&core.data_dir).join(id.to_string());
    if versions.exists() {
        std::fs::remove_dir_all(versions)?;
    }
    core.db.with(|c| {
        c.execute("DELETE FROM skills WHERE id = ?1", [id])?;
        Ok(())
    })
}

/// One change at a time to where skills are kept: a restore, and a pass of the host's curation.
pub static PASS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Where an archived skill goes: managed ones under `skills-managed/.archive/<scope>/`, the user's under
/// `skills-stash/<skill id>/`, as the directory name it had. Something there already (a skill whose creation was
/// undone into the same place) gets a time suffix.
pub fn stash_target(data_dir: &Path, s: &Skill, now: i64) -> anyhow::Result<PathBuf> {
    let from = Path::new(&s.dir);
    let name = from
        .file_name()
        .ok_or_else(|| anyhow!("bad skill directory {}", s.dir))?
        .to_string_lossy()
        .into_owned();
    let parent = match (s.kind, s.scope()) {
        (Kind::Managed, Scope::Project(id)) => managed_dir(data_dir)
            .join(".archive")
            .join(format!("project-{id}")),
        (Kind::Managed, Scope::Bot(id)) => managed_dir(data_dir)
            .join(".archive")
            .join(format!("bot-{id}")),
        (Kind::Managed, Scope::All) => managed_dir(data_dir).join(".archive"),
        _ => data_dir.join("skills-stash").join(s.id.to_string()),
    };
    let to = parent.join(&name);
    Ok(if to.exists() {
        parent.join(format!("{name}-{now}"))
    } else {
        to
    })
}

/// A history line of a skill moved by the curation or put back (`action`: stale, archived, merged, restored).
pub fn move_event(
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

/// Puts an archived skill back where it was (8.4): refused while something is at that place (the user made the
/// skill again, say), the parent is made again if it is gone, and the clock starts from now.
pub fn restore(core: &Core, skill_id: i64) -> anyhow::Result<Skill> {
    restore_in_group(core, skill_id, None)
}

pub fn restore_in_group(core: &Core, skill_id: i64, group: Option<&str>) -> anyhow::Result<Skill> {
    let _pass = PASS.lock().unwrap_or_else(|e| e.into_inner());
    let s = core
        .db
        .with(|c| get(c, skill_id))?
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
        move_event(&tx, &s, "restored", "user", group, &summary)?;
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
    sync(core)?;
    core.db
        .with(|c| get(c, skill_id))?
        .ok_or_else(|| anyhow!("the skill is gone"))
}
