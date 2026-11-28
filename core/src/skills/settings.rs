//! The user's switches on a skill (design-skills 10.1): off, pinned, locked. They live in the row, never in the
//! skill's files, and follow the row when the skill moves or is renamed.

use anyhow::ensure;
use rusqlite::params;

use super::*;

fn set_flag(core: &Core, id: i64, column: &str, on: bool) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            &format!("UPDATE skills SET {column} = ?2 WHERE id = ?1"),
            params![id, on],
        )?)
    })?;
    ensure!(n == 1, "no skill #{id}");
    Ok(())
}

/// The user's switch: a disabled skill is out of the prompt and cannot be read, but keeps its name.
pub fn set_disabled(core: &Core, id: i64, disabled: bool) -> anyhow::Result<()> {
    set_flag(core, id, "disabled", disabled)
}

/// The user's pin: the curator does not put the skill away however long it goes unread (8.2).
pub fn set_pinned(core: &Core, id: i64, pinned: bool) -> anyhow::Result<()> {
    set_flag(core, id, "pinned", pinned)
}

/// The user's lock (7.4): the skill is never put away automatically. It does not stop anyone changing or renaming
/// the skill. Set only from the settings screen.
pub fn set_locked(core: &Core, id: i64, locked: bool) -> anyhow::Result<()> {
    set_flag(core, id, "locked", locked)
}
