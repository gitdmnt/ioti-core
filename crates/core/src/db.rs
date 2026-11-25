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
        for sql in SCHEMA {
            conn.execute_batch(sql)?;
        }
        migrate(&conn)?;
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
];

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
}
