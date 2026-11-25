use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

const SCHEMA: &[&str] = &[
    include_str!("../schema/00_core.sql"),
    include_str!("../schema/10_bots.sql"),
    include_str!("../schema/20_issues.sql"),
    include_str!("../schema/30_stats.sql"),
    include_str!("../schema/40_forget.sql"),
];

/// ponytail: one connection behind a mutex; split into a reader pool if UI queries contend with agent writes.
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.pragma_update(None, "foreign_keys", true)?;
        // Forget is a hard delete: freed pages must not keep plaintext.
        conn.pragma_update(None, "secure_delete", true)?;
        // One transaction: a crash mid-migration leaves the old schema intact.
        let tx = conn.unchecked_transaction()?;
        let memories_v1 = memories_v2_prepare(&tx)?;
        drop_draft_reports(&tx)?;
        for sql in SCHEMA {
            tx.execute_batch(sql)?;
        }
        migrate(&tx)?;
        if memories_v1 {
            memories_v2_copy(&tx)?;
        }
        tx.commit()?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    /// Runs `f` with the connection locked. Do not hold across `.await`.
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let mut conn = self.0.lock().unwrap();
        f(&mut conn)
    }

    /// `settings` row decoded from JSON; None when unset.
    pub fn setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> anyhow::Result<Option<T>> {
        use rusqlite::OptionalExtension;
        self.with(|c| {
            let v: Option<String> = c
                .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(v.map(|v| serde_json::from_str(&v)).transpose()?)
        })
    }

    pub fn set_setting<T: serde::Serialize>(&self, key: &str, value: &T) -> anyhow::Result<()> {
        let v = serde_json::to_string(value)?;
        self.with(|c| {
            c.execute("INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", (key, v))?;
            Ok(())
        })
    }
}

/// Columns added after a table first shipped (`CREATE TABLE IF NOT EXISTS` leaves existing tables as they are).
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("bots", "tools_tasks_only", "INTEGER NOT NULL DEFAULT 0"),
    ("events", "origin", "TEXT"),
    (
        "bots",
        "memory_consolidate_pending",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("memories", "invalidate_checked_at", "INTEGER"),
    ("tasks", "role", "TEXT"),
    ("tasks", "effort", "TEXT"),
    ("bots", "model_roles", "TEXT"),
    ("tasks", "started_at", "INTEGER"),
    ("quota_snapshots", "limited", "INTEGER NOT NULL DEFAULT 0"),
];

/// Drops tables of unreleased drafts of the reports feature (a `questions` table, and `reports` with a `body`
/// column) so the schema creates the current ones. They only ever held development data.
/// ponytail: remove after the next release.
fn drop_draft_reports(conn: &Connection) -> anyhow::Result<()> {
    let draft: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('reports') WHERE name = 'body'",
        [],
        |r| r.get(0),
    )?;
    if draft {
        conn.execute_batch("DROP TABLE IF EXISTS report_items; DROP TABLE reports;")?;
    }
    conn.execute_batch("DROP TABLE IF EXISTS questions;")?;
    Ok(())
}

/// M10: `memories.layer` became `visibility` plus new columns, and the FTS index gained `title` and
/// `invalidate_note`. When the old table is present it is renamed to `memories_v1` (its FTS table and
/// triggers dropped) so the schema creates the new ones; `memories_v2_copy` then moves the rows over.
fn memories_v2_prepare(conn: &Connection) -> anyhow::Result<bool> {
    let has = |col: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('memories') WHERE name = ?1",
            [col],
            |r| r.get(0),
        )
    };
    if !has("layer")? || has("visibility")? {
        return Ok(false);
    }
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS memories_ai;
         DROP TRIGGER IF EXISTS memories_ad;
         DROP TRIGGER IF EXISTS memories_au;
         DROP TABLE IF EXISTS memories_fts;
         ALTER TABLE memories RENAME TO memories_v1;",
    )?;
    Ok(true)
}

/// profile -> pinned; log -> indexed (title = truncated text); note -> pinned (keeps expires_at); archive -> search.
/// Ids are kept, so ids quoted in threads and summaries stay valid.
fn memories_v2_copy(conn: &Connection) -> anyhow::Result<()> {
    type Old = (
        i64,
        Option<i64>,
        Option<i64>,
        String,
        String,
        i64,
        i64,
        Option<i64>,
    );
    let rows: Vec<Old> = {
        let mut st = conn.prepare(
            "SELECT id, bot_id, project_id, layer, text, created_at, updated_at, expires_at FROM memories_v1 ORDER BY id",
        )?;
        st.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut ins = conn.prepare(
        "INSERT INTO memories(id, bot_id, project_id, visibility, title, text, source, created_at, updated_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'migration', ?7, ?8, ?9)",
    )?;
    for (id, bot, project, layer, text, created, updated, expires) in rows {
        let (visibility, title) = match layer.as_str() {
            "profile" | "note" => ("pinned", String::new()),
            "log" => ("indexed", crate::memory::derive_title(&text)),
            _ => ("search", String::new()),
        };
        // Only notes ever had an expiry; keep it so their TTL semantics survive (now a demotion).
        let expires = if layer == "note" { expires } else { None };
        ins.execute(rusqlite::params![
            id, bot, project, visibility, title, text, created, updated, expires
        ])?;
    }
    conn.execute_batch("DROP TABLE memories_v1")?;
    Ok(())
}

fn migrate(conn: &Connection) -> anyhow::Result<()> {
    for (table, column, decl) in ADDED_COLUMNS {
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
            [table, column],
            |r| r.get(0),
        )?;
        if !exists {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
        }
    }
    crate::roles::migrate_legacy(conn)?;
    crate::reports::migrate_m12(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    #[test]
    fn schema_applies() {
        super::Db::open_in_memory().unwrap();
    }

    #[test]
    fn adds_columns_to_old_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE bots (id INTEGER PRIMARY KEY, name TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
               avatar TEXT NOT NULL DEFAULT '', role_prompt TEXT NOT NULL DEFAULT '', model TEXT NOT NULL,
               tools TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'idle', created_at INTEGER NOT NULL);
             INSERT INTO bots(name, model, created_at) VALUES ('old', 'p/m', 0);",
        )
        .unwrap();
        let db = super::Db::init(conn).unwrap();
        let v: i64 = db
            .with(|c| Ok(c.query_row("SELECT tools_tasks_only FROM bots", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(v, 0, "existing bots keep their tools on the main thread");
    }

    #[test]
    fn m12_reports_move_into_the_queue() {
        let conn = Connection::open_in_memory().unwrap();
        // The oldest shipped shape: `report_items` without `answer_note`.
        conn.execute_batch(
            "CREATE TABLE reports (id INTEGER PRIMARY KEY, bot_id INTEGER NOT NULL, title TEXT NOT NULL,
               status TEXT NOT NULL DEFAULT 'open', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, answered_at INTEGER);
             CREATE TABLE report_sections (id INTEGER PRIMARY KEY, report_id INTEGER NOT NULL, thread_id INTEGER NOT NULL,
               task_id INTEGER, body TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL);
             CREATE TABLE report_items (id INTEGER PRIMARY KEY, report_id INTEGER NOT NULL, section_id INTEGER NOT NULL,
               thread_id INTEGER NOT NULL, task_id INTEGER, key TEXT NOT NULL, question TEXT NOT NULL,
               context TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, options TEXT NOT NULL DEFAULT '[]', recommended TEXT,
               default_value TEXT, required INTEGER NOT NULL DEFAULT 1, answer TEXT, answered_at INTEGER);
             CREATE TABLE bots (id INTEGER PRIMARY KEY, name TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
               avatar TEXT NOT NULL DEFAULT '', role_prompt TEXT NOT NULL DEFAULT '', model TEXT NOT NULL,
               tools TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'idle', created_at INTEGER NOT NULL);
             INSERT INTO bots(name, model, created_at) VALUES ('old', 'p/m', 0);
             INSERT INTO reports(id, bot_id, title, status, created_at, updated_at, answered_at)
               VALUES (1, 1, 'Storage', 'answered', 10, 20, 30), (2, 1, 'Open one', 'open', 11, 21, NULL),
                      (3, 1, 'Moot', 'dismissed', 12, 22, 32);
             INSERT INTO report_sections(id, report_id, thread_id, body, created_at)
               VALUES (1, 1, 1, 'first', 10), (2, 1, 1, 'second', 20), (3, 2, 1, 'pending', 11);
             INSERT INTO report_items(report_id, section_id, thread_id, key, question, context, kind, options, recommended, answer)
               VALUES (1, 1, 1, 'db', 'DB?', 'why', 'choice', '[\"sqlite\",\"pg\"]', 'sqlite', 'sqlite'),
                      (2, 3, 1, 'go', 'Go?', '', 'yes_no', '[\"yes\",\"no\"]', NULL, NULL);",
        )
        .unwrap();
        let db = super::Db::init(conn).unwrap();
        type Row = (i64, String, String, String, String, Option<i64>);
        let rows: Vec<Row> = db
            .with(|c| {
                Ok(c.prepare(
                    "SELECT id, status, body, raw, note, closed_at FROM task_reports ORDER BY id",
                )?
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?)
            })
            .unwrap();
        let statuses: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
        assert_eq!(statuses, ["resolved", "queued", "dismissed"]);
        assert_eq!(rows[0].3, "# Storage\n\nfirst\n\nsecond");
        assert_eq!((rows[0].4.as_str(), rows[0].5), ("[db] sqlite", Some(30)));
        let body: crate::reports::Body = serde_json::from_str(&rows[0].2).unwrap();
        let d = &body.decisions[0];
        assert_eq!(
            (
                d.id.as_str(),
                d.reason.as_str(),
                d.recommended.as_deref(),
                d.options.len()
            ),
            ("db", "why", Some("sqlite"), 2)
        );
        assert_eq!((rows[1].4.as_str(), rows[1].5), ("", None));
        let left: i64 = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('reports','report_sections','report_items')",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(left, 0, "the old tables are gone");
    }

    #[test]
    fn migrates_memory_layers_to_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let long_log = format!("Shipped the release {}", "x".repeat(100));
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE bots (id INTEGER PRIMARY KEY, name TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
                   avatar TEXT NOT NULL DEFAULT '', role_prompt TEXT NOT NULL DEFAULT '', model TEXT NOT NULL,
                   tools TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'idle', created_at INTEGER NOT NULL);
                 INSERT INTO bots(name, model, created_at) VALUES ('old', 'p/m', 0);
                 CREATE TABLE memories (id INTEGER PRIMARY KEY, bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
                   project_id INTEGER, layer TEXT NOT NULL CHECK (layer IN ('profile','log','note','archive')),
                   text TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, expires_at INTEGER);
                 CREATE VIRTUAL TABLE memories_fts USING fts5(text, content='memories', content_rowid='id');
                 CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN
                   INSERT INTO memories_fts(rowid, text) VALUES (new.id, new.text);
                 END;",
            )
            .unwrap();
            for (id, layer, text, expires) in [
                (3, "profile", "Likes green tea", None),
                (5, "log", long_log.as_str(), None),
                (
                    8,
                    "note",
                    "Working on the zebra report",
                    Some(9_999_999_999_999i64),
                ),
                (9, "archive", "Old address", None),
            ] {
                conn.execute(
                    "INSERT INTO memories(id, bot_id, layer, text, created_at, updated_at, expires_at) VALUES (?1, 1, ?2, ?3, 10, 20, ?4)",
                    rusqlite::params![id, layer, text, expires],
                )
                .unwrap();
            }
        }
        // Twice: the second open must be a no-op.
        for _ in 0..2 {
            let db = super::Db::open(&path).unwrap();
            let rows: Vec<(i64, String, String, String, Option<i64>, String)> = db
                .with(|c| {
                    let mut st = c.prepare(
                        "SELECT id, visibility, title, text, expires_at, source FROM memories ORDER BY id",
                    )?;
                    let rows = st.query_map([], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                    })?;
                    Ok(rows.collect::<rusqlite::Result<_>>()?)
                })
                .unwrap();
            let got: Vec<(i64, &str, &str, Option<i64>)> = rows
                .iter()
                .map(|r| (r.0, r.1.as_str(), r.2.as_str(), r.4))
                .collect();
            let title = crate::memory::derive_title(&long_log);
            assert!(title.ends_with('…') && title.chars().count() == 81);
            assert_eq!(
                got,
                [
                    (3, "pinned", "", None),
                    (5, "indexed", title.as_str(), None),
                    (8, "pinned", "", Some(9_999_999_999_999)),
                    (9, "search", "", None),
                ]
            );
            assert!(rows.iter().all(|r| r.5 == "migration"));
            assert_eq!(rows[1].3, long_log, "text is kept in full");
            let (fts, old): (i64, i64) = db
                .with(|c| {
                    Ok((
                        c.query_row(
                            "SELECT rowid FROM memories_fts WHERE memories_fts MATCH 'zebra'",
                            [],
                            |r| r.get(0),
                        )?,
                        c.query_row(
                            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'memories_v1'",
                            [],
                            |r| r.get(0),
                        )?,
                    ))
                })
                .unwrap();
            assert_eq!((fts, old), (8, 0));
        }
    }
}
