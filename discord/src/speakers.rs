//! OWNER: Discord. The speaker table (`speakers`, design-crate-split 5.7.2) and the scope kind of a speaker. Core knows a
//! speaker only by its number (`channel::speaker_scope`, `events.speaker_id`, the marks); its name is read here.
//! S7 moves both to ioti-discord.

use rusqlite::{Connection, OptionalExtension};

use ioti_core::Core;
use ioti_core::channel::SPEAKER;
use ioti_core::db::Schema;
use ioti_core::scopes::{ScopeKind, Section, Use, Visible};
use ioti_core::tools::Turn;

/// The Discord tables: the speaker table.
pub const SCHEMA: Schema = Schema {
    name: "discord",
    before: none,
    sql: &[include_str!("../schema/15_speakers.sql")],
    added_columns: &[],
    migrate: none,
};

fn none(_: &Connection) -> anyhow::Result<()> {
    Ok(())
}

/// What is kept about one person (`speakers.id`), shared by every bot.
pub struct SpeakerScope;

impl ScopeKind for SpeakerScope {
    fn name(&self) -> &'static str {
        SPEAKER
    }

    /// Memory: every speaker something is kept about, whether there or not (5.7.3). Tools: those who wrote the
    /// turn's input (5.4.2), none for its tool definitions.
    fn visible(&self, core: &Core, turn: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>> {
        let ids = match use_ {
            Use::Memory => ioti_core::memory::scope_ids(core, SPEAKER)?,
            Use::Tools => turn.speakers.to_vec(),
            Use::Skills => return Ok(Vec::new()),
        };
        Ok(ids
            .into_iter()
            .map(|id| Visible::new(id, ioti_core::memory::speaker_label(core, id)))
            .collect())
    }

    fn section(&self) -> Section {
        Section {
            order: 40,
            heading: "what you keep about one person, shown when they speak (id: the number of their `speaker=\"s3\"`)",
            prefix: false,
        }
    }

    /// The speaker cards that showed the memories.
    fn forget(&self, core: &Core, id: i64) -> anyhow::Result<()> {
        ioti_core::recall::delete_cards(core, id)
    }

    /// Anyone the speaker table knows, so the first memory about a person can be written (5.3).
    fn writable(&self, core: &Core, _: &Turn<'_>, id: i64) -> anyhow::Result<bool> {
        Ok(speaker_name(core, id).is_some())
    }

    /// In a conversation with a channel, where the people speak.
    fn offered(&self, _: &Core, turn: &Turn<'_>) -> anyhow::Result<bool> {
        Ok(turn.channel.is_some())
    }

    /// The name the speaker showed last.
    fn label(&self, core: &Core, id: i64) -> Option<String> {
        speaker_name(core, id)
    }
}

/// The name a speaker showed last (`speakers.name`); None for an unknown id.
pub(crate) fn speaker_name(core: &Core, speaker: i64) -> Option<String> {
    core.db
        .with(|c| {
            Ok(
                c.query_row("SELECT name FROM speakers WHERE id = ?1", [speaker], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
        .ok()
        .flatten()
}

/// Adds the Discord user `external_id` to the speaker table, or refreshes the name they show and when they were
/// last seen; returns their id (design-platform-abstraction 4.1).
pub(crate) fn register(core: &Core, external_id: &str, name: &str) -> anyhow::Result<i64> {
    core.db.with(|c| {
        Ok(c.query_row(
            "INSERT INTO speakers(platform, external_id, name, created_at, last_seen_at) VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(platform, external_id) DO UPDATE SET name = excluded.name, last_seen_at = excluded.last_seen_at
             RETURNING id",
            rusqlite::params![crate::NAME, external_id, name, ioti_core::now_ms()],
            |r| r.get(0),
        )?)
    })
}
