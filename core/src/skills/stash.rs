//! Where put-away skills are kept, bringing one back, and deleting one for good (design-skills 8.2, 8.4 and K9).
//! The host's curation puts a skill away: the directory moves unchanged to `<data>/skills-stash/<skill id>/<name>/`
//! (`stash_target`), the row's `dir` follows it and `origin_dir` keeps where it was, so `restore` brings it back.
//! Only the user deletes for good, from the settings screen.

use anyhow::{anyhow, bail, ensure};
use rusqlite::params;

use super::*;

/// Where archived user skills are kept (not a scanned location).
pub fn stash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skills-stash")
}

/// Deletes an archived skill for good (K9; only from the settings screen): its kept directory and its row with
/// the read counts. A skill that is not archived is refused.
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
            kept.starts_with(&core.data_dir)
                && !std::fs::symlink_metadata(kept).is_ok_and(|m| m.file_type().is_symlink()),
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
    core.db.with(|c| {
        c.execute("DELETE FROM skills WHERE id = ?1", [id])?;
        Ok(())
    })
}

/// One change at a time to where skills are kept: a restore, and a pass of the host's curation.
pub static PASS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Where an archived skill goes: `skills-stash/<skill id>/`, as the directory name it had. Something there
/// already gets a time suffix.
pub fn stash_target(data_dir: &Path, s: &Skill, now: i64) -> anyhow::Result<PathBuf> {
    let from = Path::new(&s.dir);
    let name = from
        .file_name()
        .ok_or_else(|| anyhow!("bad skill directory {}", s.dir))?
        .to_string_lossy()
        .into_owned();
    let parent = stash_dir(data_dir).join(s.id.to_string());
    let to = parent.join(&name);
    Ok(if to.exists() {
        parent.join(format!("{name}-{now}"))
    } else {
        to
    })
}

/// Puts an archived skill back where it was (8.4): refused while something is at that place (the user made the
/// skill again, say), the parent is made again if it is gone, and the clock starts from now.
pub fn restore(core: &Core, skill_id: i64) -> anyhow::Result<Skill> {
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
    core.db.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE skills SET state = 'active', archived_at = NULL, archive_reason = NULL, origin_dir = NULL,
               stash_dir = NULL, dir = ?2, missing_at = NULL
             WHERE id = ?1",
            params![s.id, origin.to_string_lossy()],
        )?;
        std::fs::rename(&stash, &origin)?;
        if let Err(e) = tx.commit() {
            let _ = std::fs::rename(&origin, &stash);
            return Err(e.into());
        }
        Ok(())
    })?;
    // The per-skill stash folder is left empty; an empty folder is not worth keeping.
    if let Some(parent) = stash.parent()
        && parent.starts_with(stash_dir(&core.data_dir))
    {
        let _ = std::fs::remove_dir(parent);
    }
    sync(core)?;
    core.db
        .with(|c| get(c, skill_id))?
        .ok_or_else(|| anyhow!("the skill is gone"))
}
