//! Taking out a skill whose creation the user undid, and deleting an archived skill for good (design-skills 8.4
//! and K9). Taking out is archiving as the curator does it (`skills_curate`): the directory moves unchanged to
//! `<data>/skills-stash/<skill id>/<name>/`, the row's `dir` follows it and `origin_dir` keeps where it was, so
//! `skills_curate::restore` brings it back. Only the user deletes for good, from the settings screen.

use anyhow::{anyhow, ensure};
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
    let to = crate::skills_curate::stash_target(&core.data_dir, skill, now_ms())?;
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
