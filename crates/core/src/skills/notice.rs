//! The mid-epoch notice (design-skills 5.4, SK-D1): the prompt's skill list is frozen for the epoch, so a skill
//! added, removed or re-described since is told once, at the head of the next turn, as `<system-input>`. The
//! prefix is not touched (its cache stays warm); the next epoch's list has the change.

use rusqlite::OptionalExtension;

use super::*;
use crate::thread;

/// The notice for `thread_id`'s next turn, or None when its skills are as last told. Telling is recorded: the same
/// change is never told twice. A snapshot without a listing (written before this existed) takes the current one
/// silently.
pub fn notice(core: &Core, thread_id: i64, view: View) -> anyhow::Result<Option<String>> {
    let epoch = thread::epoch(core, thread_id)?;
    let known: Option<Option<String>> = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT skills FROM prefix_snapshots WHERE thread_id = ?1 AND epoch = ?2",
            params![thread_id, epoch],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    // No snapshot of this epoch yet: the prompt rendered next lists everything.
    let Some(known) = known else { return Ok(None) };
    let Some(all) = scanned(core) else {
        return Ok(None);
    };
    let now = listing(&all, view);
    let before: Option<Listing> = known.and_then(|k| serde_json::from_str(&k).ok());
    let text = before.as_ref().and_then(|b| describe(b, &now));
    if text.is_some() || before.is_none() {
        let json = serde_json::to_string(&now)?;
        core.db.with(|c| {
            c.execute(
                "UPDATE prefix_snapshots SET skills = ?3 WHERE thread_id = ?1 AND epoch = ?2",
                params![thread_id, epoch, json],
            )?;
            Ok(())
        })?;
    }
    Ok(text.map(|t| format!("<system-input>\n{t}\n</system-input>")))
}

/// The change from `before` to `now`, one line per skill, or None when there is none.
pub fn describe(before: &Listing, now: &Listing) -> Option<String> {
    let mut lines = Vec::new();
    for (name, description) in now {
        match before.get(name) {
            None => lines.push(format!("- new: {name}: {description}")),
            Some(old) if old != description => {
                lines.push(format!("- new description: {name}: {description}"))
            }
            Some(_) => {}
        }
    }
    for name in before.keys().filter(|n| !now.contains_key(*n)) {
        lines.push(format!("- gone (no longer available): {name}"));
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "[skills] The skills changed since the list in your prompt was written; that list stays as it is until the \
         next compaction. Use this list instead where they differ:\n{}",
        lines.join("\n")
    ))
}
