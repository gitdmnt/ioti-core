//! OWNER: Core. The database: its connection, the schemas and their migrations, and the settings.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

/// A crate's schema (design-crate-split 6.2). `Db::open_with` applies core's (`CORE`), then the hosts' in the order
/// given, all in one transaction. A host's tables may point at core's and at its own, never the other way: core's
/// tests open a database with `CORE` only.
pub struct Schema {
    pub name: &'static str,
    /// Run before the migration transaction with foreign keys off (a table set aside under another name).
    pub before: fn(&Connection) -> anyhow::Result<()>,
    pub sql: &'static [&'static str],
    /// Columns added after a table first shipped (`CREATE TABLE IF NOT EXISTS` leaves an existing table as it is).
    /// The table may be another crate's; that crate's code never reads the column.
    pub added_columns: &'static [(&'static str, &'static str, &'static str)],
    /// Run in the transaction after `sql` and `added_columns`.
    pub migrate: fn(&Connection) -> anyhow::Result<()>,
}

/// Core's tables (design-crate-split 6.1).
pub const CORE: Schema = Schema {
    name: "core",
    before: core_before,
    sql: &[
        include_str!("../schema/00_core.sql"),
        include_str!("../schema/10_threads.sql"),
        include_str!("../schema/30_stats.sql"),
        include_str!("../schema/50_skills.sql"),
    ],
    added_columns: ADDED_COLUMNS,
    migrate: core_migrate,
};

/// ponytail: one connection behind a mutex; split into a reader pool if UI queries contend with agent writes.
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    /// Core's schema only (`Core::open` takes the hosts').
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        Self::open_with(path, &[])
    }

    /// `open` in memory.
    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::open_in_memory_with(&[])
    }

    /// Core's schema, then the hosts'.
    pub fn open_with(path: &Path, hosts: &[&Schema]) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init_with(conn, hosts)
    }

    /// `open_with` in memory.
    pub fn open_in_memory_with(hosts: &[&Schema]) -> anyhow::Result<Self> {
        Self::init_with(Connection::open_in_memory()?, hosts)
    }

    /// Core's schema, then the hosts', on a connection the caller opened (a test's database of an earlier shape).
    pub fn init_with(conn: Connection, hosts: &[&Schema]) -> anyhow::Result<Self> {
        let schemas: Vec<&Schema> = std::iter::once(&CORE)
            .chain(hosts.iter().copied())
            .collect();
        for s in &schemas {
            (s.before)(&conn)?;
        }
        conn.pragma_update(None, "foreign_keys", true)?;
        // Forget is a hard delete: freed pages must not keep plaintext.
        conn.pragma_update(None, "secure_delete", true)?;
        // One transaction: a crash mid-migration leaves the old schema intact.
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        // A table set aside and copied back is pointed at by rows of others: checked at the commit.
        tx.pragma_update(None, "defer_foreign_keys", true)?;
        let memories_v1 = memories_v2_prepare(&tx)?;
        let retokenized = trigram_prepare(&tx)?;
        for s in &schemas {
            for sql in s.sql {
                tx.execute_batch(sql)?;
            }
            for (table, column, decl) in s.added_columns {
                if !has_column(&tx, table, column)? {
                    tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
                }
            }
            (s.migrate)(&tx)?;
        }
        if memories_v1 {
            memories_v2_copy(&tx)?;
        }
        trigram_fill(&tx, &retokenized)?;
        crate::thread::backfill_scopes(&tx)?;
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

/// The columns added to core's tables after they first shipped.
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("events", "origin", "TEXT"),
    ("events", "speaker_id", "INTEGER"),
    ("routines", "last_result", "TEXT"),
    ("memories", "invalidate_checked_at", "INTEGER"),
    ("quota_snapshots", "limited", "INTEGER NOT NULL DEFAULT 0"),
    ("skills", "origin_dir", "TEXT"),
    ("skills", "stash_dir", "TEXT"),
    ("prefix_snapshots", "skills", "TEXT"),
    ("requests", "cost_known", "INTEGER NOT NULL DEFAULT 0"),
    ("tool_calls", "peak_rss_bytes", "INTEGER"),
];

/// Core's tables set aside before the transaction: the S4 shapes, then the `skills` of before skills were plain
/// files.
fn core_before(conn: &Connection) -> anyhow::Result<()> {
    s4_set_aside(conn, &S4_TABLES)?;
    skills_plain_set_aside(conn)
}

/// Core's tables reshaped. The M10 memories and the trigram indexes are `Db::init_with`'s: their steps wrap every
/// schema's.
fn core_migrate(conn: &Connection) -> anyhow::Result<()> {
    s4_copy(conn)?;
    skills_plain_copy(conn)?;
    s4_requests(conn)?;
    requests_quota_cost(conn)
}

/// Fills in the cost of `antigravity-cli` requests recorded before it was converted from the catalog: rows
/// with tokens and `cost_known = 0` get the API-equivalent cost. It runs at every open but selects only
/// unconverted rows, so it changes nothing the second time. `cost_known` 63 is every amount but the miss
/// cost, which needs the thread's previous request and stays unknown.
fn requests_quota_cost(conn: &Connection) -> anyhow::Result<()> {
    use ioti_router::catalog::QUOTA_PROVIDER;
    if !has_column(conn, "requests", "cost_known")? {
        return Ok(());
    }
    let rows: Vec<(i64, String, [u64; 4])> = {
        let mut st = conn.prepare(
            "SELECT id, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens FROM requests
             WHERE provider = ?1 AND cost_known = 0
               AND input_tokens + output_tokens + cache_read_tokens + cache_write_tokens > 0",
        )?;
        st.query_map([QUOTA_PROVIDER], |r| {
            let n = |i| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
            Ok((r.get(0)?, r.get(1)?, [n(2)?, n(3)?, n(4)?, n(5)?]))
        })?
        .collect::<Result<_, _>>()?
    };
    for (id, model, [input, output, cache_read, cache_write]) in rows {
        let usage = ioti_router::Usage {
            input,
            output,
            cache_read,
            cache_write,
            ..Default::default()
        };
        let Some(c) = ioti_router::catalog::equivalent_usage_cost(QUOTA_PROVIDER, &model, &usage)
        else {
            continue;
        };
        let prompt = input + cache_read + cache_write;
        let rate_input = ioti_router::catalog::equivalent_cost(QUOTA_PROVIDER, &model, prompt)
            .map_or(0.0, |r| r.input);
        let c = [c.input, c.output, c.cache_read, c.cache_write, c.total]
            .map(Option::unwrap_or_default);
        let no_cache = prompt as f64 * rate_input / 1e6 + c[1];
        conn.execute(
            "UPDATE requests SET cost_input = ?2, cost_output = ?3, cost_cache_read = ?4, cost_cache_write = ?5,
                cost_total = ?6, cost_no_cache = ?7, cost_known = 63 WHERE id = ?1",
            rusqlite::params![id, c[0], c[1], c[2], c[3], c[4], no_cache],
        )?;
    }
    Ok(())
}

pub fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |r| r.get(0),
    )
}

pub fn has_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get(0),
    )
}

/// Skills became plain files (task #444): the history (`skill_events`, `skill_versions`), the old names
/// (`skill_aliases`), the managed kind, the project's copies of repository skills (`repo_hash`) and merging
/// (`merged_into`) went. A check cannot be altered, so a `skills` whose kind check still holds `managed` is set
/// aside as `skills_v1` like `s4_set_aside` (foreign keys off and the legacy rename, so `skill_reads` and the
/// host's tables keep pointing at `skills`), and `skills_plain_copy` moves the rows over, ids kept.
fn skills_plain_set_aside(conn: &Connection) -> anyhow::Result<()> {
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'skills'",
            [],
            |r| r.get(0),
        )
        .unwrap_or_default();
    if !sql.contains("'managed'") || has_table(conn, "skills_v1")? {
        return Ok(());
    }
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.pragma_update(None, "legacy_alter_table", true)?;
    let renamed = conn.execute_batch(
        "BEGIN IMMEDIATE;
         DROP INDEX IF EXISTS skills_name;
         ALTER TABLE skills RENAME TO skills_v1;
         COMMIT;",
    );
    if renamed.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(renamed?)
}

/// The columns of a `skills` row copied from a table with the managed kind (`skills_v1`, `skills_s3`). A managed
/// skill (under `skills-managed/`, no longer read) keeps its row as a missing skill of the kind of its scope, so
/// discovery moves the row, switches and reads with it, when the skill turns up with the same name and text in
/// a repository or a bot's directory (7.4). A merged skill was put away by curation, as an unused one is.
fn skills_without_managed() -> Vec<(&'static str, String)> {
    vec![
        (
            "kind",
            "CASE WHEN kind = 'managed' THEN CASE scope_kind WHEN 'bot' THEN 'bot' WHEN 'project' THEN 'repo' \
             ELSE 'shared' END ELSE kind END"
                .into(),
        ),
        (
            "missing_at",
            "CASE WHEN kind = 'managed' AND state <> 'archived' \
             THEN COALESCE(missing_at, CAST(strftime('%s', 'now') AS INTEGER) * 1000) ELSE missing_at END"
                .into(),
        ),
        (
            "archive_reason",
            "CASE archive_reason WHEN 'merged' THEN 'unused' WHEN 'project_removed' THEN 'scope_removed' \
             ELSE archive_reason END"
                .into(),
        ),
    ]
}

/// Moves the rows `skills_plain_set_aside` put aside and drops the skill tables that went.
fn skills_plain_copy(conn: &Connection) -> anyhow::Result<()> {
    if has_table(conn, "skills_v1")? {
        copy_columns(
            conn,
            "skills_v1",
            "skills",
            &skills_without_managed(),
            "ORDER BY id",
        )?;
        // A managed skill already moved into its project's repository or its bot's directory (or one that stood in
        // for its repository's skill) found there a row of its own: the reads, the counts, the pin and the lock go
        // to that row, which the managed one was the same skill as.
        conn.execute_batch(
            "CREATE TEMP TABLE skills_merge AS
               SELECT m.id AS old, (SELECT o.id FROM skills_v1 o
                   WHERE o.kind <> 'managed' AND o.name = m.name AND o.scope_kind = m.scope_kind
                     AND o.scope_id = m.scope_id AND o.missing_at IS NULL AND o.state <> 'archived'
                   ORDER BY o.priority, o.id LIMIT 1) AS new
               FROM skills_v1 m WHERE m.kind = 'managed' AND m.state <> 'archived';
             DELETE FROM skills_merge WHERE new IS NULL;",
        )?;
        // Every row pointing at the managed one (the reads, and the host's tables) points at the other from now.
        let pointing: Vec<(String, String)> = conn
            .prepare(
                "SELECT m.name, f.\"from\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f
                  WHERE m.type = 'table' AND f.\"table\" = 'skills' AND m.name NOT IN ('skills', 'skills_v1')",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (table, col) in pointing {
            conn.execute_batch(&format!(
                "UPDATE OR IGNORE \"{table}\" SET \"{col}\" = (SELECT new FROM skills_merge WHERE old = \"{col}\")
                   WHERE \"{col}\" IN (SELECT old FROM skills_merge);"
            ))?;
        }
        conn.execute_batch(
            "UPDATE skills SET
               read_count = read_count + (SELECT SUM(v.read_count) FROM skills v JOIN skills_merge g ON g.old = v.id
                 WHERE g.new = skills.id),
               last_read_at = (SELECT MAX(t) FROM (SELECT skills.last_read_at AS t UNION ALL
                 SELECT v.last_read_at FROM skills v JOIN skills_merge g ON g.old = v.id WHERE g.new = skills.id)),
               pinned = pinned OR (SELECT MAX(v.pinned) FROM skills v JOIN skills_merge g ON g.old = v.id
                 WHERE g.new = skills.id),
               locked = locked OR (SELECT MAX(v.locked) FROM skills v JOIN skills_merge g ON g.old = v.id
                 WHERE g.new = skills.id)
               WHERE id IN (SELECT new FROM skills_merge);
             DELETE FROM skills WHERE id IN (SELECT old FROM skills_merge);
             DROP TABLE skills_merge;
             DROP TABLE skills_v1;",
        )?;
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS skill_versions;
         DROP TABLE IF EXISTS skill_events_v1;
         DROP TABLE IF EXISTS skill_events_s3;
         DROP TABLE IF EXISTS skill_events;
         DROP TABLE IF EXISTS skill_aliases_s3;
         DROP TABLE IF EXISTS skill_aliases;",
    )?;
    Ok(())
}

/// S4 (design-crate-split 6.3): the core tables that pointed at the app's tables (bots, projects, tasks, speakers) or
/// held the app's names in a `CHECK` take the scope columns, and routines and queued inputs a thread. A foreign key
/// or check cannot be altered, so each old table is set aside as `<table>_s3` like `m16_set_aside` (foreign keys
/// off and the legacy rename, so the tables pointing at it keep pointing at the name the schema then gives the new
/// one); `s4_copy` and the app's `s4_copy_to_threads` move the rows over, ids kept. Their indexes, and the memories' FTS
/// table and triggers, go first: the schema makes them again under the same names (the copy fills the index).
/// A `<table>_s3` marks a migration a crash left half done.
/// Core's; the app sets aside `routines` and `queued_inputs` (`app::schema`), which pointed at its bots.
const S4_TABLES: [&str; 3] = ["memories", "memory_triggers", "skills"];

/// Whether `table` has the shape before S4 (a table that is not there has none).
fn before_s4(conn: &Connection, table: &str) -> anyhow::Result<bool> {
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |r| r.get(0),
        )
        .unwrap_or_default();
    Ok(match table {
        // Before M10 (`layer`) is `memories_v2_prepare`'s.
        "memories" => has_column(conn, table, "bot_id")? && has_column(conn, table, "visibility")?,
        "memory_triggers" => sql.contains("CHECK (target_kind"),
        "skills" => has_column(conn, table, "created_task")?,
        _ => has_column(conn, table, "bot_id")?,
    })
}

pub fn s4_set_aside(conn: &Connection, tables: &[&'static str]) -> anyhow::Result<()> {
    let mut old = Vec::new();
    for &table in tables {
        if before_s4(conn, table)? && !has_table(conn, &format!("{table}_s3"))? {
            old.push(table);
        }
    }
    if old.is_empty() {
        return Ok(());
    }
    let mut sql = String::from("BEGIN IMMEDIATE;\n");
    for table in &old {
        if *table == "memories" {
            sql.push_str(
                "DROP TRIGGER IF EXISTS memories_ai;
                 DROP TRIGGER IF EXISTS memories_ad;
                 DROP TRIGGER IF EXISTS memories_au;
                 DROP TABLE IF EXISTS memories_fts;\n",
            );
        }
        let indexes: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL",
            )?
            .query_map([table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for i in indexes {
            sql.push_str(&format!("DROP INDEX \"{i}\";\n"));
        }
        sql.push_str(&format!("ALTER TABLE {table} RENAME TO {table}_s3;\n"));
    }
    sql.push_str("COMMIT;");
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.pragma_update(None, "legacy_alter_table", true)?;
    let renamed = conn.execute_batch(&sql);
    if renamed.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(renamed?)
}

/// `INSERT INTO to(cols) SELECT exprs FROM from` over the columns of `to`: `exprs` gives some of them, the others
/// are copied when `from` has them and take their default when it does not (a table from before a column came).
pub fn copy_columns(
    conn: &Connection,
    from: &str,
    to: &str,
    exprs: &[(&str, String)],
    tail: &str,
) -> anyhow::Result<()> {
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1)")?
        .query_map([to], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (mut names, mut values) = (Vec::new(), Vec::new());
    for c in cols {
        if let Some((_, e)) = exprs.iter().find(|(n, _)| *n == c) {
            values.push(e.clone());
        } else if has_column(conn, from, &c)? {
            values.push(format!("\"{c}\""));
        } else {
            continue;
        }
        names.push(format!("\"{c}\""));
    }
    conn.execute_batch(&format!(
        "INSERT INTO {to}({}) SELECT {} FROM {from} {tail};",
        names.join(", "),
        values.join(", ")
    ))?;
    Ok(())
}

/// The column `col` of `table` as an expression, NULL when the table has no such column.
pub fn or_null(conn: &Connection, table: &str, col: &str) -> anyhow::Result<String> {
    Ok(if has_column(conn, table, col)? {
        col.to_string()
    } else {
        "NULL".into()
    })
}

/// Moves the rows of the memory and skill tables `s4_set_aside` put aside (6.3) and drops the old tables. A
/// memory's scope: a speaker's when it had one, else a project's, else the bot's. Core's migration runs before the
/// app's, so `m16_drop_issues` sees the triggers.
fn s4_copy(conn: &Connection) -> anyhow::Result<()> {
    if has_table(conn, "memories_s3")? {
        let speaker = or_null(conn, "memories_s3", "speaker_id")?;
        copy_columns(
            conn,
            "memories_s3",
            "memories",
            &[
                (
                    "scope_kind",
                    format!(
                        "CASE WHEN {speaker} IS NOT NULL THEN 'speaker' WHEN project_id IS NOT NULL THEN 'project' ELSE 'bot' END"
                    ),
                ),
                (
                    "scope_id",
                    format!("COALESCE({speaker}, project_id, bot_id, 0)"),
                ),
            ],
            "ORDER BY id",
        )?;
        conn.execute_batch("DROP TABLE memories_s3")?;
    }
    if has_table(conn, "memory_triggers_s3")? {
        copy_columns(
            conn,
            "memory_triggers_s3",
            "memory_triggers",
            &[],
            "ORDER BY id",
        )?;
        conn.execute_batch("DROP TABLE memory_triggers_s3")?;
    }
    if has_table(conn, "skills_s3")? {
        let mut exprs = skills_without_managed();
        exprs.extend([
            ("scope_id", "COALESCE(scope_id, 0)".into()),
            (
                "created_by_kind",
                "CASE WHEN created_task IS NOT NULL THEN 'task' END".into(),
            ),
            ("created_by_id", "created_task".into()),
        ]);
        copy_columns(conn, "skills_s3", "skills", &exprs, "ORDER BY id")?;
        conn.execute_batch("DROP TABLE skills_s3")?;
    }
    Ok(())
}

/// S4 (5.9): `requests` says what a request worked for as a scope: a project's when it had one, else the bot's;
/// a request with no thread (an image) counts for its bot.
/// Nothing points at these columns, so they are added, filled and dropped in place.
fn s4_requests(conn: &Connection) -> anyhow::Result<()> {
    if !has_column(conn, "requests", "bot_id")? {
        return Ok(());
    }
    for col in ["scope_kind TEXT", "scope_id INTEGER"] {
        let name = col.split(' ').next().unwrap_or_default();
        if !has_column(conn, "requests", name)? {
            conn.execute_batch(&format!("ALTER TABLE requests ADD COLUMN {col}"))?;
        }
    }
    conn.execute_batch(
        "UPDATE requests SET
           scope_kind = CASE WHEN thread_id IS NULL AND bot_id IS NOT NULL THEN 'bot'
             WHEN project_id IS NOT NULL THEN 'project' WHEN bot_id IS NOT NULL THEN 'bot' END,
           scope_id = CASE WHEN thread_id IS NULL AND bot_id IS NOT NULL THEN bot_id ELSE COALESCE(project_id, bot_id) END;
         ALTER TABLE requests DROP COLUMN bot_id;
         ALTER TABLE requests DROP COLUMN project_id;",
    )?;
    Ok(())
}

/// The FTS indexes made before they used the trigram tokenizer (Japanese words never matched: unicode61
/// takes a whole sentence without spaces for one word). Drops them so the schema creates trigram ones;
/// `trigram_fill` then indexes the existing rows. Returns the dropped tables.
fn trigram_prepare(conn: &Connection) -> anyhow::Result<Vec<&'static str>> {
    use rusqlite::OptionalExtension;
    let mut dropped = Vec::new();
    for table in ["memories_fts", "events_fts"] {
        let sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .optional()?;
        if sql.is_some_and(|s| !s.contains("trigram")) {
            conn.execute_batch(&format!("DROP TABLE {table}"))?;
            dropped.push(table);
        }
    }
    Ok(dropped)
}

fn trigram_fill(conn: &Connection, tables: &[&str]) -> anyhow::Result<()> {
    if tables.contains(&"memories_fts") {
        conn.execute_batch("INSERT INTO memories_fts(memories_fts) VALUES ('rebuild')")?;
    }
    if tables.contains(&"events_fts") {
        let mut events = conn.prepare("SELECT id, kind, body FROM events ORDER BY id")?;
        let mut rows = events.query([])?;
        let mut ins = conn.prepare("INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)")?;
        while let Some(r) = rows.next()? {
            let (id, kind, body): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            // An event the indexer cannot read is left out, as relocate does.
            if let Ok(text) = crate::thread::index_text(&kind, &body) {
                ins.execute(rusqlite::params![id, text])?;
            }
        }
    }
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
        "INSERT INTO memories(id, scope_kind, scope_id, visibility, title, text, source, created_at, updated_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'migration', ?7, ?8, ?9)",
    )?;
    for (id, bot, project, layer, text, created, updated, expires) in rows {
        let (kind, scope_id) = match project {
            Some(p) => ("project", p),
            None => ("bot", bot.unwrap_or(0)),
        };
        let (visibility, title) = match layer.as_str() {
            "profile" | "note" => ("pinned", String::new()),
            "log" => ("indexed", crate::memory::derive_title(&text)),
            _ => ("search", String::new()),
        };
        // Only notes ever had an expiry; keep it so their TTL semantics survive (now a demotion).
        let expires = if layer == "note" { expires } else { None };
        ins.execute(rusqlite::params![
            id, kind, scope_id, visibility, title, text, created, updated, expires
        ])?;
    }
    conn.execute_batch("DROP TABLE memories_v1")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    /// A host's schema: one table of its own, pointing at core's.
    const HOST: super::Schema = super::Schema {
        name: "host",
        before: |_| Ok(()),
        sql: &[
            "CREATE TABLE IF NOT EXISTS hosts (id INTEGER PRIMARY KEY, thread_id INTEGER REFERENCES threads(id));",
        ],
        added_columns: &[],
        migrate: |_| Ok(()),
    };

    #[test]
    fn quota_provider_requests_are_converted_once() {
        let db = super::Db::open_in_memory().unwrap();
        db.with(|c| {
                for (provider, model, known) in [
                    ("antigravity-cli", "gemini-4-neon", 0),
                    ("antigravity-cli", "no-such-model-anywhere", 0),
                    ("antigravity-cli", "gemini-4-neon", 16),
                    ("anthropic", "gemini-4-neon", 0),
                ] {
                    c.execute(
                        "INSERT INTO requests(ts, thread_kind, provider, model, api, stop_reason, duration_ms,
                           input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, context_window, cost_known,
                           cost_input, cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache)
                         VALUES (1, 'channel', ?1, ?2, 'x', 'stop', 1, 1000000, 1000000, 0, 0, 0, ?3, 0, 0, 0, 0, 0, 0)",
                        rusqlite::params![provider, model, known],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let rows = |db: &super::Db| {
            db.with(|c| {
                let mut st = c.prepare(
                    "SELECT cost_known, cost_total, cost_no_cache FROM requests ORDER BY id",
                )?;
                Ok(st
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, f64>(1)?,
                            r.get::<_, f64>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap()
        };
        db.with(|c| super::requests_quota_cost(c)).unwrap();
        let first = rows(&db);
        assert_eq!(
            first,
            vec![
                (63, 18.0, 18.0),
                (0, 0.0, 0.0),
                (16, 0.0, 0.0),
                (0, 0.0, 0.0)
            ]
        );
        db.with(|c| super::requests_quota_cost(c)).unwrap();
        assert_eq!(rows(&db), first);
    }

    #[test]
    fn schema_applies() {
        super::Db::open_in_memory().unwrap();
    }

    /// The `skills` of before task #444: the history, the old names and the managed kind go, the rows and their
    /// reads stay (ids kept), a managed skill's row is a missing one of its scope's kind.
    #[test]
    fn skills_become_plain_files_and_keep_their_rows_and_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn.execute_batch(include_str!("../schema/00_core.sql"))
            .unwrap();
        conn.execute_batch(include_str!("testdata/skills_before_plain.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at, pinned, locked, read_count)
               VALUES (1, 'shared', 'all', 0, 's', '/s', 0, 1, 1, 2);
             INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at, repo_hash, priority)
               VALUES (2, 'managed', 'project', 4, 'p', '/m/project-4/p', 0, 'h', -1);
             INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at, merged_into, state,
                 archive_reason, missing_at)
               VALUES (3, 'managed', 'bot', 7, 'b', '/m/.archive/bot-7/b', 0, 1, 'archived', 'merged', NULL);
             INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at)
               VALUES (4, 'managed', 'bot', 7, 'c', '/m/bot-7/c', 0);
             INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at, read_count, last_read_at)
               VALUES (5, 'managed', 'project', 4, 'q', '/m/project-4/q', 0, 2, 9);
             INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at, read_count, last_read_at)
               VALUES (6, 'repo', 'project', 4, 'q', '/r/.agents/skills/q', 0, 1, 5);
             INSERT INTO skill_reads(ts, skill_id) VALUES (1, 1), (2, 2), (3, 2), (5, 6), (8, 5), (9, 5);
             INSERT INTO skill_events(id, ts, skill_id, name, action, actor) VALUES (7, 1, 1, 's', 'created', 'user');
             INSERT INTO skill_versions(event_id, skill_id, rel_path, existed) VALUES (7, 1, 'SKILL.md', 0);
             INSERT INTO skill_aliases(skill_id, alias, scope_kind, scope_id, reason, created_at)
               VALUES (1, 'old', 'all', 0, 'renamed', 0);",
        )
        .unwrap();
        let db = super::Db::init_with(conn, &[]).unwrap();
        let check = |db: &super::Db| {
            db.with(|c| {
                for gone in [
                    "skill_events",
                    "skill_versions",
                    "skill_aliases",
                    "skills_v1",
                ] {
                    assert!(!super::has_table(c, gone)?, "{gone}");
                }
                for gone in ["repo_hash", "merged_into"] {
                    assert!(!super::has_column(c, "skills", gone)?, "{gone}");
                }
                let sql: String = c.query_row(
                    "SELECT sql FROM sqlite_master WHERE name = 'skill_reads'",
                    [],
                    |r| r.get(0),
                )?;
                assert!(sql.contains("REFERENCES skills(id)"), "{sql}");
                type Row = (i64, String, bool, bool, bool, i64, Option<String>);
                let rows: Vec<Row> = c
                    .prepare(
                        "SELECT id, kind, missing_at IS NOT NULL, pinned, locked, read_count, archive_reason
                           FROM skills ORDER BY id",
                    )?
                    .query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                assert_eq!(
                    rows,
                    vec![
                        (1, "shared".into(), false, true, true, 2, None),
                        (2, "repo".into(), true, false, false, 0, None),
                        (3, "bot".into(), false, false, false, 0, Some("unused".into())),
                        (4, "bot".into(), true, false, false, 0, None),
                        // The managed `q` already moved into the repository: its row goes, its reads follow.
                        (6, "repo".into(), false, false, false, 3, None),
                    ]
                );
                let reads: i64 = c.query_row("SELECT COUNT(*) FROM skill_reads", [], |r| r.get(0))?;
                assert_eq!(reads, 6);
                let moved: (i64, i64) = c.query_row(
                    "SELECT COUNT(*), (SELECT last_read_at FROM skills WHERE id = 6) FROM skill_reads WHERE skill_id = 6",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                assert_eq!(moved, (3, 9));
                let idx: i64 = c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name = 'skills_name' AND tbl_name = 'skills'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(idx, 1);
                let bad: i64 = c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0))?;
                assert_eq!(bad, 0);
                Ok(())
            })
            .unwrap()
        };
        check(&db);
        drop(db);
        // The migration runs once: the new shape opens as it is.
        check(&super::Db::open(&path).unwrap());
    }

    /// a foreign key names, and none of the ioti app's.
    #[test]
    fn core_schema_stands_alone() {
        let tables = |db: &super::Db| -> Vec<String> {
            db.with(|c| {
                Ok(c.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
            })
            .unwrap()
        };
        let core = super::Db::open_in_memory_with(&[]).unwrap();
        let names = tables(&core);
        let referenced: Vec<(String, String)> = core
            .with(|c| {
                let mut out = Vec::new();
                for t in &names {
                    let mut st = c.prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")?;
                    for to in st.query_map([t], |r| r.get::<_, String>(0))? {
                        out.push((t.clone(), to?));
                    }
                }
                Ok(out)
            })
            .unwrap();
        assert!(!referenced.is_empty());
        for (from, to) in &referenced {
            assert!(names.contains(to), "{from} points at {to}, not core's");
        }
        for app in [
            "bots",
            "tasks",
            "projects",
            "notification_log",
            "forget_jobs",
            "skill_reviews",
            "speakers",
        ] {
            assert!(!names.contains(&app.to_string()), "{app} is the app's");
        }
        core.with(|c| {
            assert!(!super::has_column(c, "threads", "bot_id")?);
            Ok(())
        })
        .unwrap();
        let with_host = tables(&super::Db::open_in_memory_with(&[&HOST]).unwrap());
        assert!(names.iter().all(|t| with_host.contains(t)) && with_host.contains(&"hosts".into()));
    }

    /// Opens a copy of a real database with core's schema only, as a host with other schemas would, but without
    /// them: `HARNESS_DB_COPY=<copy.db> cargo test -p ioti-core -- --ignored real_copy`. A copy of the current
    /// shape keeps every table, index, trigger and row (the migrations of the whole database, the host's tables
    /// included, are the ioti app's test). Make the copy with
    /// `sqlite3 'file:<data dir>/harness.db?mode=ro' "VACUUM INTO '<copy.db>'"`.
    #[test]
    #[ignore]
    fn opens_a_real_copy_with_cores_schema_only() {
        let path = std::env::var("HARNESS_DB_COPY").expect("HARNESS_DB_COPY");
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("harness.db");
        std::fs::copy(&path, &copy).unwrap();
        let (current, had_known, had_peak, shape, tables, amounts, merged) = {
            let c = Connection::open(&copy).unwrap();
            // Managed skills already moved next to a row of their own: their rows go (`skills_plain_copy`).
            let merged: i64 = if super::has_column(&c, "skills", "repo_hash").unwrap() {
                c.query_row(
                    "SELECT COUNT(*) FROM skills m WHERE m.kind = 'managed' AND m.state <> 'archived' AND EXISTS
                       (SELECT 1 FROM skills o WHERE o.kind <> 'managed' AND o.name = m.name
                          AND o.scope_kind = m.scope_kind AND o.scope_id = m.scope_id AND o.missing_at IS NULL
                          AND o.state <> 'archived')",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
            } else {
                0
            };
            let current = !super::has_column(&c, "memories", "bot_id").unwrap()
                && !super::has_column(&c, "threads", "kind").unwrap();
            let had_known = super::has_column(&c, "requests", "cost_known").unwrap();
            let had_peak = super::has_column(&c, "tool_calls", "peak_rss_bytes").unwrap();
            let amounts: (i64, f64, f64) = c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(cost_total), 0), COALESCE(SUM(cost_no_cache), 0) FROM requests", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            (
                current,
                had_known,
                had_peak,
                schema_sql(&c),
                table_counts(&c),
                amounts,
                merged,
            )
        };
        assert!(
            current,
            "the copy is older than the current shape; the ioti app's test migrates it"
        );
        super::Db::open(&copy).unwrap();
        let c = Connection::open(&copy).unwrap();
        // Before task #770 the stats had no memory: `tool_calls.peak_rss_bytes` and the sample tables are new.
        let samples = ["process_samples", "agent_samples", "idx_process_samples_ts"];
        let schema_sql = |c: &Connection| {
            let mut v = schema_sql(c);
            if !had_peak {
                v.retain(|(_, n, _)| !samples.contains(&n.as_str()));
                for (_, n, sql) in &mut v {
                    if n == "tool_calls" {
                        let s = sql.as_mut().unwrap();
                        assert!(s.ends_with(", peak_rss_bytes INTEGER)"), "{s}");
                        *s = s.replace(", peak_rss_bytes INTEGER)", ")");
                    }
                }
            }
            v
        };
        let table_counts = |c: &Connection| {
            let mut v = table_counts(c);
            v.retain(|(t, _)| had_peak || !samples.contains(&t.as_str()));
            v
        };
        // Before task #444 the skills had a history; it goes, and `skills` is made again with its rows.
        let skill_table = |name: &str| name.starts_with("skill");
        let plain = !tables.iter().any(|(t, _)| t == "skill_events");
        if had_known && plain {
            assert_eq!(schema_sql(&c), shape);
        }
        if had_known && !plain {
            let others = |v: Vec<(String, String, Option<String>)>| -> Vec<_> {
                v.into_iter().filter(|(_, n, _)| !skill_table(n)).collect()
            };
            assert_eq!(others(schema_sql(&c)), others(shape.clone()));
        }
        let after = table_counts(&c);
        let keep = |v: &[(String, i64)], merged: i64| -> Vec<(String, i64)> {
            v.iter()
                .filter(|(t, _)| {
                    !["skill_events", "skill_versions", "skill_aliases"].contains(&t.as_str())
                })
                .map(|(t, n)| (t.clone(), if t == "skills" { n - merged } else { *n }))
                .collect()
        };
        assert_eq!(keep(&after, 0), keep(&tables, merged));
        for gone in ["skill_events", "skill_versions", "skill_aliases"] {
            assert!(!super::has_table(&c, gone).unwrap(), "{gone}");
        }
        let managed: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM skills WHERE dir LIKE '%/skills-managed/%' AND missing_at IS NULL AND state <> 'archived'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(managed, 0, "a managed skill's row is a missing one");
        let after: (i64, f64, f64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(cost_total), 0), COALESCE(SUM(cost_no_cache), 0) FROM requests", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).unwrap();
        assert_eq!(after, amounts);
        if !had_known {
            assert_eq!(
                c.query_row(
                    "SELECT COUNT(*) FROM requests WHERE cost_known != 0",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
        }
    }

    /// Every table, index and trigger with its SQL, by name.
    fn schema_sql(c: &Connection) -> Vec<(String, String, Option<String>)> {
        c.prepare("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Every table's row count, by name.
    fn table_counts(c: &Connection) -> Vec<(String, i64)> {
        let names: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
            .into_iter()
            .map(|t| {
                let n = c
                    .query_row(&format!("SELECT COUNT(*) FROM \"{t}\""), [], |r| r.get(0))
                    .unwrap();
                (t, n)
            })
            .collect()
    }

    /// Another connection writes all along. A transaction that reads first and begins deferred fails at its
    /// first write with SQLITE_BUSY_SNAPSHOT (517), which `busy_timeout` does not wait out: the migration and
    /// the writes begin immediate. The writer leaves the lock free between its writes as a real one does:
    /// one that takes it back within microseconds starves `busy_timeout`, which polls up to 100 ms apart.
    #[test]
    fn writes_wait_for_another_writer() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.db");
        let db = super::Db::open(&path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let (path, stop) = (path.clone(), stop.clone());
            move || {
                let mut c = Connection::open(&path).unwrap();
                let pause = std::time::Duration::from_millis(1);
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let tx = c
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                        .unwrap();
                    tx.execute(
                        "INSERT INTO settings(key, value) VALUES ('writer', ?1)
                           ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [i],
                    )
                    .unwrap();
                    std::thread::sleep(pause);
                    tx.commit().unwrap();
                    std::thread::sleep(pause);
                    i += 1;
                }
            }
        });
        let mut migrations = Vec::new();
        for _ in 0..20 {
            migrations.push(super::Db::open(&path).err());
        }
        let core = crate::Core::with_db(
            db,
            dir.path().to_path_buf(),
            None,
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
            Arc::new(ioti_router::AuthStore::in_memory()),
            crate::fallback_runtime(),
        );
        let mut writes = Vec::new();
        for i in 0..20 {
            let w = ioti_router::quota::QuotaWindow {
                provider: "anthropic".into(),
                window: "5h".into(),
                used_fraction: f64::from(i) / 100.0,
                resets_at: None,
                limited: false,
            };
            writes.push(crate::stats::record_quota_headers(&core, &[w]).err());
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        let failed = |r: Vec<Option<anyhow::Error>>| {
            r.into_iter()
                .flatten()
                .map(|e| format!("{e:?}"))
                .collect::<Vec<_>>()
        };
        assert_eq!((failed(migrations), failed(writes)), (vec![], vec![]));
    }
}
