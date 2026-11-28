use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

const SCHEMA: &[&str] = &[
    include_str!("../schema/00_core.sql"),
    include_str!("../schema/10_bots.sql"),
    include_str!("../schema/20_projects.sql"),
    include_str!("../schema/30_stats.sql"),
    include_str!("../schema/40_forget.sql"),
    include_str!("../schema/50_skills.sql"),
    QUEUED_INPUTS,
];

/// Messages the user queued for a busy conversation (Ctrl/Cmd+Enter, `bots::queue_user_message`), oldest first; each starts
/// a turn of its own once the running one ends. Forget does not search it: a row lives only until that turn.
/// ponytail: here rather than in `schema/10_bots.sql`, which was outside task #138's scope; move it there.
const QUEUED_INPUTS: &str = "CREATE TABLE IF NOT EXISTS queued_inputs (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE, -- the conversation it waits for
  text TEXT NOT NULL,     -- as typed: shown while it waits, and put back in the box when taken back
  content TEXT NOT NULL,  -- JSON ioti_router::Content list the turn gets (a skill invocation expanded)
  created_at INTEGER NOT NULL
);";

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
        m16_set_aside(&conn)?;
        u1_set_aside(&conn)?;
        skill_events_v2_set_aside(&conn)?;
        s4_set_aside(&conn)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // Forget is a hard delete: freed pages must not keep plaintext.
        conn.pragma_update(None, "secure_delete", true)?;
        // One transaction: a crash mid-migration leaves the old schema intact.
        let tx = conn.unchecked_transaction()?;
        // A copied row may point at one copied after it (`skills.merged_into`): checked at the commit.
        tx.pragma_update(None, "defer_foreign_keys", true)?;
        let memories_v1 = memories_v2_prepare(&tx)?;
        let retokenized = trigram_prepare(&tx)?;
        drop_draft_reports(&tx)?;
        for sql in SCHEMA {
            tx.execute_batch(sql)?;
        }
        m16_copy(&tx)?;
        skill_events_v2_copy(&tx)?;
        s4_copy(&tx)?;
        migrate(&tx)?;
        if memories_v1 {
            memories_v2_copy(&tx)?;
        }
        trigram_fill(&tx, &retokenized)?;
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
    // Sidebar order; 0 = not yet assigned (set to the id, the former order, right after the migration).
    ("bots", "sort_order", "INTEGER NOT NULL DEFAULT 0"),
    ("bots", "tools_tasks_only", "INTEGER NOT NULL DEFAULT 0"),
    ("events", "origin", "TEXT"),
    ("events", "speaker_id", "INTEGER"),
    ("routines", "last_result", "TEXT"),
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
    // M16: tasks work in a project worktree and are integrated into its default branch.
    ("tasks", "isolation", "TEXT NOT NULL DEFAULT 'worktree'"),
    ("tasks", "worktree", "TEXT"),
    ("tasks", "branch", "TEXT"),
    ("tasks", "base_sha", "TEXT"),
    ("tasks", "base_ref", "TEXT"),
    ("tasks", "merge_state", "TEXT NOT NULL DEFAULT 'none'"),
    ("tasks", "merged_sha", "TEXT"),
    ("tasks", "integrate", "TEXT"),
    ("tasks", "pr_number", "INTEGER"),
    ("tasks", "pr_url", "TEXT"),
    ("tasks", "github_issue", "INTEGER"),
    ("tasks", "hold", "INTEGER NOT NULL DEFAULT 0"),
    ("tasks", "scope", "TEXT"),
    ("user_forms", "answered_via", "TEXT"),
    ("bots", "avatar_subject", "TEXT NOT NULL DEFAULT ''"),
    ("bots", "unread", "INTEGER NOT NULL DEFAULT 0"),
    ("task_reports", "card_event", "INTEGER"),
    ("skills", "origin_dir", "TEXT"),
    ("skills", "stash_dir", "TEXT"),
    ("prefix_snapshots", "skills", "TEXT"),
    (
        "projects",
        "skills_repo_autofix",
        "INTEGER NOT NULL DEFAULT 1",
    ),
    // SK-U2: the place a move started from, and when the user opened the line.
    ("skill_events", "moved_from", "TEXT"),
    ("skill_events", "opened_at", "INTEGER"),
    // SK-P1: a repository's skill is fixed in a copy the project keeps (design-skills 7.7).
    ("skills", "repo_hash", "TEXT"),
    // U1 (design-thread-unification 3.3): the bot a thread belongs to is the host's column (no CREATE has it);
    // a bot points at its default conversation, a forget job and a skill review at their work threads.
    (
        "threads",
        "bot_id",
        "INTEGER REFERENCES bots(id) ON DELETE CASCADE",
    ),
    ("bots", "thread_id", "INTEGER REFERENCES threads(id)"),
    (
        "forget_jobs",
        "thread_id",
        "INTEGER REFERENCES threads(id) ON DELETE SET NULL",
    ),
    (
        "skill_reviews",
        "thread_id",
        "INTEGER REFERENCES threads(id) ON DELETE SET NULL",
    ),
];

/// Settings of the removed issue scheduler and worker, GitHub issue sync and needs_input escalation.
const REMOVED_SETTINGS: &[&str] = &[
    "max_concurrent_issues",
    "github_sync_interval_secs",
    "fallback_models",
    "escalate_after_min",
];

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |r| r.get(0),
    )
}

fn has_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get(0),
    )
}

/// M16 (issues removed, projects slimmed): `projects` loses the worker columns and `threads` loses `issue_id`.
/// A column that is part of a foreign key cannot be dropped, so the old tables are set aside as `*_m15` and
/// the schema creates the new ones; `m16_copy` then moves the rows over.
///
/// Runs before the migration transaction because it needs foreign keys off: with them on, a rename
/// rewrites the `REFERENCES` of every child table (tasks, events, memories, ...) to follow the old table.
/// Each rename is atomic, and `m16_copy` keys on the `*_m15` tables, so a crash in between is finished by
/// the next start.
fn m16_set_aside(conn: &Connection) -> anyhow::Result<()> {
    let projects =
        has_column(conn, "projects", "worker_model")? && !has_table(conn, "projects_m15")?;
    let threads = has_column(conn, "threads", "issue_id")? && !has_table(conn, "threads_m15")?;
    if !projects && !threads {
        return Ok(());
    }
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.pragma_update(None, "legacy_alter_table", true)?;
    let renamed = (|| -> rusqlite::Result<()> {
        if projects {
            conn.execute_batch("ALTER TABLE projects RENAME TO projects_m15")?;
        }
        if threads {
            conn.execute_batch("ALTER TABLE threads RENAME TO threads_m15")?;
        }
        Ok(())
    })();
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(renamed?)
}

/// `skill_events` from task #100 allowed only the actions and actors of the first writes; its action `CHECK` now
/// holds the full design-skills 4.4 list. A check cannot be altered, so the old table is set aside as
/// `skill_events_v1` (foreign keys off, as in `m16_set_aside`, so `skill_versions` keeps referencing
/// `skill_events`), the schema makes the new one and `skill_events_v2_copy` moves the rows over, ids kept.
fn skill_events_v2_set_aside(conn: &Connection) -> anyhow::Result<()> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'skill_events'",
            [],
            |r| r.get(0),
        )
        .ok();
    if !sql.is_some_and(|s| !s.contains("'merged'")) || has_table(conn, "skill_events_v1")? {
        return Ok(());
    }
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.pragma_update(None, "legacy_alter_table", true)?;
    let renamed = conn.execute_batch(
        "BEGIN;
         DROP INDEX IF EXISTS skill_events_skill;
         ALTER TABLE skill_events RENAME TO skill_events_v1;
         COMMIT;",
    );
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(renamed?)
}

fn skill_events_v2_copy(conn: &Connection) -> anyhow::Result<()> {
    if has_table(conn, "skill_events_v1")? {
        conn.execute_batch(
            "INSERT INTO skill_events(id, ts, skill_id, name, action, actor, group_id, summary)
               SELECT id, ts, skill_id, name, action, actor, group_id, summary FROM skill_events_v1 ORDER BY id;
             DROP TABLE skill_events_v1;",
        )?;
    }
    Ok(())
}

/// Moves the rows of the tables `m16_set_aside` renamed into the new ones (ids kept) and drops the old ones.
/// Nothing references `*_m15`, so the drops cascade nowhere.
fn m16_copy(conn: &Connection) -> anyhow::Result<()> {
    if has_table(conn, "projects_m15")? {
        // The shipped app never had a project; rows are carried over as far as the new shape allows
        // (name and path are unique now, so a duplicate is dropped).
        conn.execute_batch(
            "INSERT OR IGNORE INTO projects(id, name, path, default_branch, bot_id, created_at)
               SELECT id, name, path, default_branch, bot_id, created_at FROM projects_m15 ORDER BY id;
             DROP TABLE projects_m15;",
        )?;
    }
    if has_table(conn, "threads_m15")? {
        // The threads of before M16 still have `kind`: U1 (`u1_copy`) moves them into the threads of now.
        conn.execute_batch(
            "CREATE TABLE threads_u1 AS SELECT id, kind, bot_id, epoch, created_at FROM threads_m15;
             DROP TABLE threads_m15;",
        )?;
    }
    Ok(())
}

/// M16: drops what only issues used. Runs after `m16_copy` (no table references `issues` by then).
fn m16_drop_issues(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS issue_comments;
         DROP TABLE IF EXISTS issue_deps;
         DROP TABLE IF EXISTS issues;
         DROP TABLE IF EXISTS issue_transitions;
         DROP INDEX IF EXISTS idx_requests_issue;",
    )?;
    for table in ["requests", "tool_calls", "notification_log"] {
        if has_column(conn, table, "issue_id")? {
            conn.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN issue_id"))?;
        }
    }
    // A memory that waited for an issue can no longer be invalidated by it: mark it for review instead.
    conn.execute_batch(
        "UPDATE memories SET stale = 1 WHERE id IN (SELECT memory_id FROM memory_triggers WHERE target_kind = 'issue');
         DELETE FROM memory_triggers WHERE target_kind = 'issue';",
    )?;
    for key in REMOVED_SETTINGS {
        conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    }
    Ok(())
}

/// U1 (design-thread-unification 4.2): threads lose `kind`, places become the channel columns of threads and a
/// `chat` place's tools a row of `tool_lists`. The old table is set aside as `threads_u1` like `m16_set_aside`
/// (foreign keys off, so events, tasks, prefix_snapshots, journal, limit_waits and places keep referencing
/// `threads`); the schema makes the new one and `u1_copy` moves the rows. `threads_u1` marks a migration a crash
/// left half done.
fn u1_set_aside(conn: &Connection) -> anyhow::Result<()> {
    if !has_column(conn, "threads", "kind")? || has_table(conn, "threads_u1")? {
        return Ok(());
    }
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.pragma_update(None, "legacy_alter_table", true)?;
    let renamed = conn.execute_batch("ALTER TABLE threads RENAME TO threads_u1");
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(renamed?)
}

/// Moves the rows of `threads_u1` (ids, epochs, owners kept) with their place into the new threads, writes the
/// default conversations into `bots.thread_id`, empties skill review threads and drops forget threads (there is
/// no row pointing at them before U1), then drops `places` and `threads_u1`. Runs after `ADDED_COLUMNS`
/// (`threads.bot_id`, `bots.thread_id`). A database from before places gets an empty one to join.
fn u1_copy(conn: &Connection) -> anyhow::Result<()> {
    if !has_table(conn, "threads_u1")? {
        return Ok(());
    }
    if !has_table(conn, "places")? {
        conn.execute_batch(
            "CREATE TABLE places (id INTEGER PRIMARY KEY, bot_id INTEGER, thread_id INTEGER, platform TEXT,
               kind TEXT, channel_id TEXT, name TEXT, tier TEXT)",
        )?;
    }
    let mut chat: Vec<&str> = crate::discord::CHANNEL_DEFAULT.to_vec();
    chat.sort_unstable();
    let chat = serde_json::to_string(&chat)?;
    conn.execute_batch(
        "INSERT INTO threads(id, bot_id, epoch, platform, address, label, created_at)
           SELECT t.id, t.bot_id, t.epoch,
                  p.platform, p.bot_id || '/' || p.channel_id,
                  CASE WHEN p.id IS NULL THEN ''
                       WHEN p.kind = 'dm' THEN 'a direct message'
                       WHEN trim(p.name) = '' THEN 'a channel of a server'
                       ELSE '#' || ltrim(trim(p.name), '#') END,
                  t.created_at
           FROM threads_u1 t LEFT JOIN places p ON p.thread_id = t.id
           ORDER BY t.id;
         UPDATE bots SET thread_id = (SELECT MIN(id) FROM threads_u1 WHERE bot_id = bots.id AND kind = 'bot');
         DELETE FROM events WHERE thread_id IN (SELECT id FROM threads_u1 WHERE kind = 'skill');
         DELETE FROM prefix_snapshots WHERE thread_id IN (SELECT id FROM threads_u1 WHERE kind = 'skill');
         DELETE FROM journal WHERE thread_id IN (SELECT id FROM threads_u1 WHERE kind = 'skill');
         DELETE FROM limit_waits WHERE thread_id IN (SELECT id FROM threads_u1 WHERE kind = 'skill');
         DELETE FROM threads WHERE id IN (SELECT id FROM threads_u1 WHERE kind = 'forget');",
    )?;
    conn.execute(
        "INSERT INTO tool_lists(scope_kind, scope_id, tools)
           SELECT 'thread', t.id, ?1
           FROM threads_u1 t LEFT JOIN places p ON p.thread_id = t.id
           WHERE t.kind = 'channel' AND p.tier IS NOT 'full'",
        [chat],
    )?;
    conn.execute_batch("DROP TABLE places; DROP TABLE threads_u1;")?;
    Ok(())
}

/// S4 (design-crate-split 6.3): the core tables that pointed at the app's tables (bots, projects, tasks, speakers) or
/// held the app's names in a `CHECK` take the scope columns, and routines and queued inputs a thread. A foreign key
/// or check cannot be altered, so each old table is set aside as `<table>_s3` like `m16_set_aside` (foreign keys
/// off and the legacy rename, so the tables pointing at it keep pointing at the name the schema then gives the new
/// one); `s4_copy` and `s4_copy_to_threads` move the rows over, ids kept. Their indexes, and the memories' FTS
/// table and triggers, go first: the schema makes them again under the same names (the copy fills the index).
/// A `<table>_s3` marks a migration a crash left half done.
const S4_TABLES: [&str; 7] = [
    "memories",
    "memory_triggers",
    "skills",
    "skill_events",
    "skill_aliases",
    "routines",
    "queued_inputs",
];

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
        "skill_events" => has_column(conn, table, "task_id")?,
        "skill_aliases" => sql.contains("CHECK (scope_kind"),
        _ => has_column(conn, table, "bot_id")?,
    })
}

fn s4_set_aside(conn: &Connection) -> anyhow::Result<()> {
    let mut old = Vec::new();
    for table in S4_TABLES {
        if before_s4(conn, table)? && !has_table(conn, &format!("{table}_s3"))? {
            old.push(table);
        }
    }
    if old.is_empty() {
        return Ok(());
    }
    let mut sql = String::from("BEGIN;\n");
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
fn copy_columns(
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
fn or_null(conn: &Connection, table: &str, col: &str) -> anyhow::Result<String> {
    Ok(if has_column(conn, table, col)? {
        col.to_string()
    } else {
        "NULL".into()
    })
}

/// Moves the rows of the memory and skill tables `s4_set_aside` put aside (6.3) and drops the old tables. A
/// memory's scope: a speaker's when it had one, else a project's, else the bot's. Runs before `migrate`, so
/// `m16_drop_issues` sees the triggers.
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
        copy_columns(
            conn,
            "skills_s3",
            "skills",
            &[
                ("scope_id", "COALESCE(scope_id, 0)".into()),
                (
                    "created_by_kind",
                    "CASE WHEN created_task IS NOT NULL THEN 'task' END".into(),
                ),
                ("created_by_id", "created_task".into()),
                (
                    "archive_reason",
                    "CASE archive_reason WHEN 'project_removed' THEN 'scope_removed' ELSE archive_reason END"
                        .into(),
                ),
            ],
            "ORDER BY id",
        )?;
        conn.execute_batch("DROP TABLE skills_s3")?;
    }
    if has_table(conn, "skill_events_s3")? {
        copy_columns(
            conn,
            "skill_events_s3",
            "skill_events",
            &[
                (
                    "origin_kind",
                    "CASE WHEN task_id IS NOT NULL THEN 'task' END".into(),
                ),
                ("origin_id", "task_id".into()),
            ],
            "ORDER BY id",
        )?;
        conn.execute_batch("DROP TABLE skill_events_s3")?;
    }
    if has_table(conn, "skill_aliases_s3")? {
        copy_columns(
            conn,
            "skill_aliases_s3",
            "skill_aliases",
            &[("scope_id", "COALESCE(scope_id, 0)".into())],
            "ORDER BY id",
        )?;
        conn.execute_batch("DROP TABLE skill_aliases_s3")?;
    }
    Ok(())
}

/// Moves the routines and queued inputs `s4_set_aside` put aside to their bot's default conversation (5.5) and
/// drops the old tables. Runs after `u1_copy`, which gives a database from before it `bots.thread_id`.
fn s4_copy_to_threads(conn: &Connection) -> anyhow::Result<()> {
    for table in ["routines", "queued_inputs"] {
        let old = format!("{table}_s3");
        if has_table(conn, &old)? {
            copy_columns(
                conn,
                &old,
                table,
                &[(
                    "thread_id",
                    "(SELECT thread_id FROM bots WHERE bots.id = bot_id)".into(),
                )],
                "WHERE (SELECT thread_id FROM bots WHERE bots.id = bot_id) IS NOT NULL ORDER BY id",
            )?;
            conn.execute_batch(&format!("DROP TABLE {old}"))?;
        }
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
            if let Ok(text) = crate::forget::index_text(&kind, &body) {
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

fn migrate(conn: &Connection) -> anyhow::Result<()> {
    for (table, column, decl) in ADDED_COLUMNS {
        if !has_column(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
        }
    }
    // The first SK-P1 marked reviews that might write a task's worktree; nothing writes one now.
    if has_column(conn, "skill_reviews", "in_turn")? {
        conn.execute_batch("ALTER TABLE skill_reviews DROP COLUMN in_turn")?;
    }
    conn.execute_batch("UPDATE bots SET sort_order = id WHERE sort_order = 0")?;
    crate::roles::migrate_legacy(conn)?;
    crate::reports::migrate_m12(conn)?;
    m16_drop_issues(conn)?;
    u1_copy(conn)?;
    s4_copy_to_threads(conn)?;
    s4_requests(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rusqlite::Connection;

    #[test]
    fn schema_applies() {
        super::Db::open_in_memory().unwrap();
    }

    /// The column the first SK-P1 added to `skill_reviews` goes, rows kept; `skills` gets `repo_hash`.
    #[test]
    fn the_reviews_in_turn_column_is_dropped() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE skill_reviews (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, task_id INTEGER NOT NULL,
               tool_calls INTEGER NOT NULL DEFAULT 0, method TEXT NOT NULL, result TEXT,
               in_turn INTEGER NOT NULL DEFAULT 0);
             INSERT INTO skill_reviews(id, ts, task_id, method, in_turn) VALUES (3, 1, 9, 'fork', 1);",
        )
        .unwrap();
        let db = super::Db::init(conn).unwrap();
        db.with(|c| {
            assert!(!super::has_column(c, "skill_reviews", "in_turn")?);
            assert!(super::has_column(c, "skills", "repo_hash")?);
            let id: i64 = c.query_row("SELECT id FROM skill_reviews", [], |r| r.get(0))?;
            assert_eq!(id, 3);
            Ok(())
        })
        .unwrap();
    }

    /// A database as the app before M16 left it, with rows in every table the migration touches.
    fn m15_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("testdata/schema_m15.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'p/m', 0);
             INSERT INTO projects(id, name, path, default_branch, test_cmd, bot_id, worker_model, budget_usd, concurrency, created_at)
               VALUES (3, 'web', '/repo/web', 'trunk', 'cargo test', 1, 'p/m', 5.0, 2, 7),
                      (4, 'web', '/repo/other', 'main', NULL, NULL, NULL, NULL, 1, 8);
             INSERT INTO issues(id, project_id, title, created_at) VALUES (9, 3, 'old issue', 0);
             INSERT INTO issue_deps(issue_id, depends_on) VALUES (9, 9);
             INSERT INTO issue_comments(issue_id, author, body, created_at) VALUES (9, 'user', 'c', 0);
             INSERT INTO issue_transitions(ts, issue_id, project_id, to_state) VALUES (1, 9, 3, 'queued');
             INSERT INTO threads(id, kind, bot_id, issue_id, epoch, created_at)
               VALUES (1, 'bot', 1, NULL, 2, 5), (2, 'task', 1, NULL, 0, 6), (3, 'worker', NULL, 9, 0, 7);
             INSERT INTO tasks(id, bot_id, thread_id, project_id, title, model, status, created_at, updated_at)
               VALUES (1, 1, 2, 3, 't', 'p/m', 'done', 0, 0);
             INSERT INTO events(thread_id, epoch, kind, body, created_at) VALUES (1, 2, 'message', '{}', 0), (2, 0, 'message', '{}', 0);
             INSERT INTO prefix_snapshots(thread_id, epoch, blocks, hashes) VALUES (1, 2, '[]', '{}');
             INSERT INTO memories(id, bot_id, project_id, visibility, text, created_at, updated_at)
               VALUES (1, 1, NULL, 'pinned', 'waits for the issue', 0, 0), (2, NULL, 3, 'pinned', 'project note', 0, 0),
                      (3, 1, NULL, 'pinned', 'waits for the task', 0, 0);
             INSERT INTO memory_triggers(memory_id, target_kind, target_id, event, action)
               VALUES (1, 'issue', 9, 'done', 'expire'), (3, 'task', 1, 'done', 'expire');
             INSERT INTO requests(ts, thread_id, thread_kind, bot_id, project_id, issue_id, provider, model, api, stop_reason,
                 duration_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                 cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
               VALUES (1, 3, 'worker', NULL, 3, 9, 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0.5, 0.5, 1);
             INSERT INTO tool_calls(ts, thread_id, issue_id, tool, duration_ms, is_error, args_chars, result_chars) VALUES (1, 3, 9, 'bash', 1, 0, 1, 1);
             INSERT INTO notification_log(ts, kind, channel, issue_id, bot_id, ok) VALUES (1, 'issue_done', 'os', 9, NULL, 1);
             INSERT INTO settings(key, value) VALUES ('max_concurrent_issues', '2'), ('github_sync_interval_secs', '300'),
               ('fallback_models', '[]'), ('escalate_after_min', '15'), ('max_concurrent_tasks', '4');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn m16_removes_issues_and_keeps_everything_else() {
        let db = super::Db::init(m15_db()).unwrap();
        db.with(|c| {
            let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
            for gone in [
                "issues",
                "issue_deps",
                "issue_comments",
                "issue_transitions",
                "projects_m15",
                "threads_m15",
            ] {
                assert!(!super::has_table(c, gone)?, "{gone} is dropped");
            }
            for (table, column) in [
                ("threads", "issue_id"),
                ("requests", "issue_id"),
                ("tool_calls", "issue_id"),
                ("notification_log", "issue_id"),
                ("projects", "worker_model"),
                ("projects", "budget_usd"),
            ] {
                assert!(!super::has_column(c, table, column)?, "{table}.{column}");
            }
            // No table was left pointing at a renamed one.
            assert_eq!(
                n("SELECT COUNT(*) FROM sqlite_master WHERE sql LIKE '%!_m15%' ESCAPE '!'"),
                0
            );
            assert_eq!(n("SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);

            // Projects keep their id (tasks and memories point at it); the duplicate name is dropped.
            let p: (i64, String, String, String, String, Option<i64>, i64) = c.query_row(
                "SELECT id, name, path, default_branch, integrate, bot_id, created_at FROM projects",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )?;
            assert_eq!(
                p,
                (
                    3,
                    "web".into(),
                    "/repo/web".into(),
                    "trunk".into(),
                    "local".into(),
                    Some(1),
                    7
                )
            );
            // Threads keep id, epoch and their children, the worker thread included.
            assert_eq!(
                n("SELECT COUNT(*) FROM threads t JOIN events e ON e.thread_id = t.id WHERE t.id = 1 AND t.epoch = 2 AND t.created_at = 5"),
                1
            );
            assert_eq!(n("SELECT COUNT(*) FROM threads"), 3);
            assert_eq!(n("SELECT COUNT(*) FROM events"), 2);
            assert_eq!(n("SELECT COUNT(*) FROM prefix_snapshots"), 1);
            assert_eq!(
                n("SELECT COUNT(*) FROM tasks WHERE project_id = 3 AND thread_id = 2 AND isolation = 'worktree'
                     AND merge_state = 'none' AND hold = 0 AND worktree IS NULL AND base_ref IS NULL"),
                1
            );
            assert_eq!(
                n("SELECT COUNT(*) FROM memories WHERE scope_kind = 'project' AND scope_id = 3"),
                1
            );
            // The memory that waited for an issue is marked for review; the task trigger stays.
            assert_eq!(n("SELECT stale FROM memories WHERE id = 1"), 1);
            assert_eq!(n("SELECT stale FROM memories WHERE id = 3"), 0);
            assert_eq!(
                n("SELECT COUNT(*) FROM memory_triggers WHERE target_kind = 'task'"),
                n("SELECT COUNT(*) FROM memory_triggers")
            );
            // Stats rows stay, without the issue column.
            assert_eq!(
                n("SELECT COUNT(*) FROM requests WHERE scope_kind = 'project' AND scope_id = 3"),
                1
            );
            assert_eq!(n("SELECT COUNT(*) FROM tool_calls"), 1);
            assert_eq!(n("SELECT COUNT(*) FROM notification_log"), 1);
            let keys: Vec<String> = c
                .prepare("SELECT key FROM settings ORDER BY key")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(keys, ["max_concurrent_tasks"]);

            // Foreign keys are enforced against the new tables.
            c.execute("INSERT INTO task_deps(task_id, depends_on) VALUES (1, 1)", [])?;
            assert!(
                c.execute(
                    "INSERT INTO events(thread_id, epoch, kind, body, created_at) VALUES (99, 0, 'message', '{}', 0)",
                    []
                )
                .is_err()
            );
            c.execute("DELETE FROM threads WHERE id = 2", [])?;
            assert_eq!(n("SELECT COUNT(*) FROM tasks"), 0, "cascade from the new threads table");
            // A memory points at no project since S4: `scopes::forget` deletes a removed project's.
            c.execute("DELETE FROM projects WHERE id = 3", [])?;
            assert_eq!(n("SELECT COUNT(*) FROM memories WHERE scope_kind = 'project'"), 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn m16_finishes_after_a_crash_between_rename_and_copy() {
        let conn = m15_db();
        super::m16_set_aside(&conn).unwrap();
        assert!(super::has_table(&conn, "threads_m15").unwrap());
        // The next start: nothing to set aside, the copy still runs.
        let db = super::Db::init(conn).unwrap();
        db.with(|c| {
            let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
            assert_eq!(n("SELECT COUNT(*) FROM threads"), 3);
            assert_eq!(n("SELECT COUNT(*) FROM projects"), 1);
            assert_eq!(n("SELECT COUNT(*) FROM events"), 2);
            assert!(!super::has_table(c, "threads_m15")?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn migration_runs_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.db");
        m15_db()
            .execute("VACUUM INTO ?1", [path.to_string_lossy()])
            .unwrap();
        super::Db::open(&path).unwrap();
        let db = super::Db::open(&path).unwrap();
        db.with(|c| {
            assert_eq!(
                c.query_row("SELECT COUNT(*) FROM threads", [], |r| r.get::<_, i64>(0))?,
                3
            );
            Ok(())
        })
        .unwrap();
    }

    /// A database as the app left it before U1 (`testdata/schema_p6.sql`): a thread of every kind and places of
    /// every shape. Bot 1: default conversation 1, a task 2, a forget pass 3, a skill review 4, a `chat` place
    /// `#general` on thread 5 and a `full` one on thread 6; bot 2: default conversation 8, a DM place on thread 7
    /// and a `chat` place without a name on thread 9, of the same channel id as bot 1's.
    fn p6_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("testdata/schema_p6.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'p/m', 0), (2, 'b', 'p/m', 0);
             INSERT INTO threads(id, kind, bot_id, epoch, created_at) VALUES
               (1, 'bot', 1, 2, 10), (2, 'task', 1, 0, 11), (3, 'forget', NULL, 0, 12), (4, 'skill', 1, 1, 13),
               (5, 'channel', 1, 3, 14), (6, 'channel', 1, 0, 15), (7, 'channel', 2, 0, 16), (8, 'bot', 2, 0, 17),
               (9, 'channel', 2, 0, 18);
             INSERT INTO places(bot_id, thread_id, platform, kind, guild_id, channel_id, name, tier, created_at) VALUES
               (1, 5, 'discord', 'channel', 'g', 'c1', 'general', 'chat', 0),
               (1, 6, 'discord', 'channel', 'g', 'c2', '#lounge', 'full', 0),
               (2, 7, 'discord', 'dm', NULL, 'd1', 'arx', 'chat', 0),
               (2, 9, 'discord', 'channel', 'g', 'c1', ' ', 'chat', 0);
             INSERT INTO tasks(id, bot_id, thread_id, title, model, created_at, updated_at) VALUES (1, 1, 2, 't', 'p/m', 0, 0);
             INSERT INTO events(thread_id, epoch, kind, body, created_at) VALUES
               (1, 2, 'message', '{}', 0), (2, 0, 'message', '{}', 0), (3, 0, 'message', '{}', 0),
               (4, 1, 'message', '{}', 0), (5, 3, 'message', '{}', 0);
             INSERT INTO prefix_snapshots(thread_id, epoch, blocks, hashes) VALUES (1, 2, '[]', '{}'), (4, 1, '[]', '{}');
             INSERT INTO journal(thread_id, state, updated_at) VALUES (4, '{}', 0);",
        )
        .unwrap();
        conn
    }

    /// U1 (design-thread-unification 4.4): ids, epochs, owners and events stay; places become channel columns,
    /// a `chat` place's tools the Discord default list; the default conversations are the `bot` threads; skill
    /// review threads are emptied and forget threads dropped.
    #[test]
    fn u1_folds_places_into_threads() {
        let db = super::Db::init(p6_db()).unwrap();
        db.with(|c| {
            let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
            for gone in ["places", "threads_u1"] {
                assert!(!super::has_table(c, gone)?, "{gone} is dropped");
            }
            assert!(!super::has_column(c, "threads", "kind")?);
            assert_eq!(
                n("SELECT COUNT(*) FROM sqlite_master WHERE sql LIKE '%threads!_u1%' ESCAPE '!'"),
                0
            );
            assert_eq!(n("SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);

            type Row = (i64, Option<i64>, i64, Option<String>, Option<String>, String, i64);
            let rows: Vec<Row> = c
                .prepare("SELECT id, bot_id, epoch, platform, address, label, created_at FROM threads ORDER BY id")?
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let d = || Some("discord".to_string());
            let none = || (None, None, String::new());
            let want: Vec<Row> = [
                (1, Some(1), 2, none(), 10),
                (2, Some(1), 0, none(), 11),
                (4, Some(1), 1, none(), 13),
                (5, Some(1), 3, (d(), Some("1/c1".into()), "#general".into()), 14),
                (6, Some(1), 0, (d(), Some("1/c2".into()), "#lounge".into()), 15),
                (7, Some(2), 0, (d(), Some("2/d1".into()), "a direct message".into()), 16),
                (8, Some(2), 0, none(), 17),
                (9, Some(2), 0, (d(), Some("2/c1".into()), "a channel of a server".into()), 18),
            ]
            .into_iter()
            .map(|(id, bot, epoch, (p, a, l), at)| (id, bot, epoch, p, a, l, at))
            .collect();
            assert_eq!(rows, want);

            assert_eq!(n("SELECT thread_id FROM bots WHERE id = 1"), 1);
            assert_eq!(n("SELECT thread_id FROM bots WHERE id = 2"), 8);
            let lists: Vec<(String, i64, String)> = c
                .prepare("SELECT scope_kind, scope_id, tools FROM tool_lists ORDER BY scope_id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let chat = serde_json::to_string(&crate::discord::channel_default()).unwrap();
            assert_eq!(
                lists,
                [5, 7, 9].map(|t| ("thread".to_string(), t, chat.clone())),
                "the `chat` places only: no list for a `full` place, a default conversation or a work thread"
            );

            // Events stay but in the forget thread (dropped) and the skill review's (emptied).
            assert_eq!(n("SELECT COUNT(*) FROM events"), 3);
            assert_eq!(n("SELECT COUNT(*) FROM events WHERE thread_id IN (1, 2, 5)"), 3);
            assert_eq!(n("SELECT COUNT(*) FROM prefix_snapshots"), 1);
            assert_eq!(n("SELECT COUNT(*) FROM journal"), 0);
            assert_eq!(n("SELECT COUNT(*) FROM tasks WHERE thread_id = 2"), 1);
            for (table, column) in [
                ("threads", "bot_id"),
                ("bots", "thread_id"),
                ("forget_jobs", "thread_id"),
                ("skill_reviews", "thread_id"),
            ] {
                assert!(super::has_column(c, table, column)?, "{table}.{column}");
            }

            // One conversation per connection and channel: the same channel on another connection is another.
            assert!(
                c.execute(
                    "INSERT INTO threads(bot_id, platform, address, created_at) VALUES (1, 'discord', '1/c1', 0)",
                    []
                )
                .is_err()
            );
            assert!(
                c.execute("INSERT INTO threads(platform, created_at) VALUES ('discord', 0)", [])
                    .is_err(),
                "a channel has both its platform and address"
            );
            // A bot goes with its threads (the default one points back at it) and their children.
            c.execute("DELETE FROM bots WHERE id = 1", [])?;
            assert_eq!(n("SELECT COUNT(*) FROM threads WHERE bot_id = 1"), 0);
            assert_eq!(n("SELECT COUNT(*) FROM events"), 0);
            assert_eq!(n("SELECT COUNT(*) FROM tasks"), 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn u1_finishes_after_a_crash_between_rename_and_copy() {
        let conn = p6_db();
        super::u1_set_aside(&conn).unwrap();
        assert!(super::has_table(&conn, "threads_u1").unwrap());
        // The next start: nothing to set aside, the copy still runs.
        let db = super::Db::init(conn).unwrap();
        db.with(|c| {
            let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
            assert_eq!(n("SELECT COUNT(*) FROM threads"), 8);
            assert_eq!(n("SELECT COUNT(*) FROM tool_lists"), 3);
            assert_eq!(n("SELECT COUNT(*) FROM events"), 3);
            assert!(!super::has_table(c, "threads_u1")? && !super::has_table(c, "places")?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn u1_runs_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.db");
        p6_db()
            .execute("VACUUM INTO ?1", [path.to_string_lossy()])
            .unwrap();
        let rows = |db: &super::Db| -> Vec<(i64, Option<String>, String)> {
            db.with(|c| {
                Ok(
                    c.prepare("SELECT id, address, label FROM threads ORDER BY id")?
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<rusqlite::Result<_>>()?,
                )
            })
            .unwrap()
        };
        let first = rows(&super::Db::open(&path).unwrap());
        let db = super::Db::open(&path).unwrap();
        assert_eq!(rows(&db), first);
        db.with(|c| {
            assert_eq!(
                c.query_row("SELECT COUNT(*) FROM tool_lists", [], |r| r
                    .get::<_, i64>(0))?,
                3
            );
            Ok(())
        })
        .unwrap();
    }

    /// A database as S3 left it (`testdata/schema_s3.sql`), with rows of every shape S4 moves. Bots 1 and 2 with
    /// default conversations 1 and 2; bot 1 leads project 5, whose task 9 works on thread 3; speaker 7.
    fn s3_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("testdata/schema_s3.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'a', 'p/m', 0), (2, 'b', 'p/m', 0);
             INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0), (2, 2, 0), (3, 1, 0);
             UPDATE bots SET thread_id = id;
             INSERT INTO projects(id, name, path, default_branch, bot_id, created_at) VALUES (5, 'p', '/p', 'main', 1, 0);
             INSERT INTO tasks(id, bot_id, thread_id, project_id, title, model, created_at, updated_at)
               VALUES (9, 1, 3, 5, 't', 'p/m', 0, 0);
             INSERT INTO speakers(id, platform, external_id, name, created_at, last_seen_at)
               VALUES (7, 'discord', '70', 'arx', 0, 0);
             INSERT INTO memories(id, bot_id, project_id, speaker_id, visibility, title, text, created_at, updated_at)
               VALUES (1, 1, NULL, NULL, 'pinned', '', 'the zebra of bot a', 0, 0),
                      (2, NULL, 5, NULL, 'indexed', 'proj', 'the project fact', 0, 0),
                      (3, 1, NULL, 7, 'pinned', '', 'arx as bot a knows them', 0, 0),
                      (4, 2, NULL, 7, 'indexed', '', 'arx as bot b knows them', 0, 0),
                      (5, 2, NULL, NULL, 'search', '', 'the zebra of bot b', 0, 0);
             INSERT INTO memory_triggers(id, memory_id, target_kind, target_id, event, action)
               VALUES (1, 1, 'task', 9, 'done', 'expire'), (2, 5, 'memory', 1, 'changed', 'review');
             INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at, created_task, merged_into, state,
                 archive_reason)
               VALUES (1, 'shared', 'all', NULL, 's', '/s', 0, NULL, 2, 'archived', 'merged'),
                      (2, 'bot', 'bot', 1, 'b', '/b', 0, NULL, NULL, 'active', NULL),
                      (3, 'managed', 'project', 5, 'm', '/m', 0, 9, NULL, 'archived', 'project_removed');
             INSERT INTO skill_events(id, ts, skill_id, name, action, actor, task_id, summary)
               VALUES (1, 0, 3, 'm', 'created', 'review', 9, ''), (2, 0, 2, 'b', 'patched', 'user', NULL, '');
             INSERT INTO skill_versions(event_id, skill_id, rel_path, existed) VALUES (1, 3, 'SKILL.md', 0);
             INSERT INTO skill_reads(ts, skill_id, thread_id, bot_id) VALUES (0, 2, 1, 1);
             INSERT INTO skill_feedback(ts, skill_id, task_id, verdict) VALUES (0, 3, 9, 'helped');
             INSERT INTO skill_aliases(skill_id, alias, scope_kind, scope_id, reason, created_at)
               VALUES (1, 'old', 'all', NULL, 'renamed', 0);
             INSERT INTO routines(id, bot_id, cron, prompt) VALUES (1, 2, '0 9 * * *', 'check');
             INSERT INTO queued_inputs(id, bot_id, text, content, created_at) VALUES (1, 1, 'hi', '[]', 0);
             INSERT INTO requests(id, ts, thread_id, thread_kind, bot_id, project_id, provider, model, api, stop_reason,
                 duration_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                 cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
               VALUES (1, 0, 1, 'bot', 1, NULL, 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
                      (2, 0, 3, 'task', 1, 5, 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
                      (3, 0, NULL, 'memory', 2, NULL, 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
                      (4, 0, NULL, 'image', 1, 5, 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);",
        )
        .unwrap();
        conn
    }

    /// What S4 left of `s3_db`, as rows.
    fn s4_rows(c: &Connection) -> rusqlite::Result<Vec<String>> {
        let rows = |sql: &str| -> rusqlite::Result<Vec<String>> {
            let mut st = c.prepare(sql)?;
            let n = st.column_count();
            st.query_map([], |r| {
                (0..n)
                    .map(|i| {
                        Ok(match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => "NULL".to_string(),
                            rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                            rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into(),
                            v => format!("{v:?}"),
                        })
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(|v| v.join("|"))
            })?
            .collect()
        };
        let mut out = Vec::new();
        for sql in [
            "SELECT id, scope_kind, scope_id, visibility, text FROM memories ORDER BY id",
            "SELECT id, memory_id, target_kind FROM memory_triggers ORDER BY id",
            "SELECT id, scope_kind, scope_id, created_by_kind, created_by_id, merged_into, archive_reason FROM skills ORDER BY id",
            "SELECT id, skill_id, actor, origin_kind, origin_id FROM skill_events ORDER BY id",
            "SELECT skill_id, scope_kind, scope_id FROM skill_aliases",
            "SELECT id, thread_id, prompt FROM routines",
            "SELECT id, thread_id, text FROM queued_inputs",
            "SELECT id, thread_id, scope_kind, scope_id FROM requests ORDER BY id",
            "SELECT COUNT(*) FROM skill_versions v JOIN skill_events e ON e.id = v.event_id",
            "SELECT COUNT(*) FROM skill_reads r JOIN skills s ON s.id = r.skill_id",
            "SELECT COUNT(*) FROM skill_feedback f JOIN skills s ON s.id = f.skill_id",
            "SELECT rowid FROM memories_fts WHERE memories_fts MATCH 'zebra' ORDER BY rowid",
        ] {
            out.extend(rows(sql)?);
        }
        Ok(out)
    }

    /// S4 (design-crate-split 6.3): memories take a scope (a speaker's, a project's or the bot's), skills and their
    /// history name the task they came from without pointing at it, routines and queued inputs a thread, requests
    /// a scope; ids, children and the full-text index stay, nothing points at an old table and the foreign keys
    /// left point where they did.
    #[test]
    fn s4_moves_the_columns_and_keeps_the_rows() {
        let db = super::Db::init(s3_db()).unwrap();
        db.with(|c| {
            let want = [
                "1|bot|1|pinned|the zebra of bot a",
                "2|project|5|indexed|the project fact",
                "3|speaker|7|pinned|arx as bot a knows them",
                "4|speaker|7|indexed|arx as bot b knows them",
                "5|bot|2|search|the zebra of bot b",
                "1|1|task",
                "2|5|memory",
                "1|all|0|NULL|NULL|2|merged",
                "2|bot|1|NULL|NULL|NULL|NULL",
                "3|project|5|task|9|NULL|scope_removed",
                "1|3|review|task|9",
                "2|2|user|NULL|NULL",
                "1|all|0",
                "1|2|check",
                "1|1|hi",
                "1|1|bot|1",
                "2|3|project|5",
                "3|NULL|bot|2",
                "4|NULL|bot|1",
                "1",
                "1",
                "1",
                "1",
                "5",
            ];
            assert_eq!(s4_rows(c)?, want);
            let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
            assert_eq!(
                n("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE '%!_s3' ESCAPE '!' OR sql LIKE '%!_s3%' ESCAPE '!'"),
                0
            );
            assert_eq!(n("SELECT COUNT(*) FROM pragma_foreign_key_check"), 0);
            for (table, column) in [
                ("memories", "bot_id"),
                ("memories", "project_id"),
                ("memories", "speaker_id"),
                ("skills", "created_task"),
                ("skill_events", "task_id"),
                ("routines", "bot_id"),
                ("queued_inputs", "bot_id"),
                ("requests", "bot_id"),
                ("requests", "project_id"),
            ] {
                assert!(!super::has_column(c, table, column)?, "{table}.{column}");
            }
            for (index, table) in [
                ("memories_scope", "memories"),
                ("memory_triggers_target", "memory_triggers"),
                ("memory_triggers_memory", "memory_triggers"),
                ("skills_name", "skills"),
                ("skill_events_skill", "skill_events"),
                ("skill_aliases_alias", "skill_aliases"),
            ] {
                let on: String = c.query_row(
                    "SELECT tbl_name FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index],
                    |r| r.get(0),
                )?;
                assert_eq!(on, table, "{index}");
            }
            // Core's tables point at no app table: any kind and any id go in.
            c.execute(
                "INSERT INTO memory_triggers(memory_id, target_kind, target_id, event, action) VALUES (2, 'ticket', 1, 'done', 'review')",
                [],
            )?;
            c.execute(
                "INSERT INTO skills(kind, scope_kind, scope_id, name, dir, created_at, created_by_kind, created_by_id)
                 VALUES ('managed', 'discord_role', 42, 'r', '/r', 0, 'task', 999)",
                [],
            )?;
            // The foreign keys left go where they went: a memory's triggers, a thread's routines (a bot's threads
            // with the bot) and a skill's history go with them; a bot's memories stay for `scopes::forget`.
            c.execute("DELETE FROM memories WHERE id = 1", [])?;
            assert_eq!(n("SELECT COUNT(*) FROM memory_triggers WHERE memory_id = 1"), 0);
            c.execute("DELETE FROM bots WHERE id = 2", [])?;
            assert_eq!(n("SELECT COUNT(*) FROM routines"), 0);
            assert_eq!(n("SELECT COUNT(*) FROM memories WHERE scope_kind = 'bot' AND scope_id = 2"), 1);
            c.execute("DELETE FROM skills WHERE id = 3", [])?;
            assert_eq!(n("SELECT COUNT(*) FROM skill_events WHERE skill_id = 3"), 0);
            assert_eq!(n("SELECT COUNT(*) FROM skill_versions"), 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn s4_finishes_after_a_crash_between_rename_and_copy() {
        let conn = s3_db();
        super::s4_set_aside(&conn).unwrap();
        assert!(
            super::has_table(&conn, "memories_s3").unwrap()
                && !super::has_table(&conn, "memories").unwrap()
        );
        let want = s4_rows(&super::Db::init(s3_db()).unwrap().0.lock().unwrap()).unwrap();
        let db = super::Db::init(conn).unwrap();
        assert_eq!(db.with(|c| Ok(s4_rows(c)?)).unwrap(), want);
    }

    #[test]
    fn s4_runs_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("harness.db");
        s3_db()
            .execute("VACUUM INTO ?1", [path.to_string_lossy()])
            .unwrap();
        let first = super::Db::open(&path)
            .unwrap()
            .with(|c| Ok(s4_rows(c)?))
            .unwrap();
        let db = super::Db::open(&path).unwrap();
        assert_eq!(db.with(|c| Ok(s4_rows(c)?)).unwrap(), first);
    }

    /// Migrates a copy of a real database: `HARNESS_DB_COPY=/tmp/copy.db cargo test --workspace -- --ignored real_copy`.
    /// Make the copy with `sqlite3 'file:<data dir>/harness.db?mode=ro' "VACUUM INTO '/tmp/copy.db'"`.
    #[test]
    #[ignore]
    fn migrates_a_real_copy() {
        let path = std::env::var("HARNESS_DB_COPY").expect("HARNESS_DB_COPY");
        let count = |c: &Connection, table: &str| -> i64 {
            c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        const KEPT: [&str; 9] = [
            "bots",
            "threads",
            "events",
            "tasks",
            "task_reports",
            "memories",
            "prefix_snapshots",
            "requests",
            "tool_calls",
        ];
        let before: Vec<i64> = {
            let c = Connection::open(&path).unwrap();
            // U1 drops forget threads and empties skill review threads (design-thread-unification 4.2).
            let gone = |c: &Connection, sql: &str| -> i64 {
                if !super::has_column(c, "threads", "kind").unwrap() {
                    return 0;
                }
                c.query_row(sql, [], |r| r.get(0)).unwrap()
            };
            KEPT.iter()
                .map(|t| {
                    count(&c, t)
                        - match *t {
                            "threads" => {
                                gone(&c, "SELECT COUNT(*) FROM threads WHERE kind = 'forget'")
                            }
                            "events" | "prefix_snapshots" => gone(
                                &c,
                                &format!(
                                    "SELECT COUNT(*) FROM {t} WHERE thread_id IN
                                       (SELECT id FROM threads WHERE kind IN ('forget', 'skill'))"
                                ),
                            ),
                            _ => 0,
                        }
                })
                .collect()
        };
        let s4 = S4Before::read(&Connection::open(&path).unwrap());
        let mut tables: Option<Vec<(String, i64)>> = None;
        for _ in 0..2 {
            let db = super::Db::open(std::path::Path::new(&path)).unwrap();
            s4.check(&db);
            // The second start changes nothing.
            let now = db.with(|c| Ok(table_counts(c))).unwrap();
            if let Some(first) = &tables {
                assert_eq!(&now, first);
            }
            tables = Some(now);
            db.with(|c| {
                let after: Vec<i64> = KEPT.iter().map(|t| count(c, t)).collect();
                assert_eq!(before, after, "{KEPT:?}");
                assert!(
                    !super::has_table(c, "issues")?
                        && !super::has_column(c, "threads", "issue_id")?
                );
                // U1: every bot has its default conversation, which has no channel and no tool list.
                assert!(!super::has_table(c, "places")? && !super::has_column(c, "threads", "kind")?);
                let n = |sql: &str| -> rusqlite::Result<i64> { c.query_row(sql, [], |r| r.get(0)) };
                assert_eq!(
                    n("SELECT COUNT(*) FROM bots b JOIN threads t ON t.id = b.thread_id
                         WHERE t.bot_id = b.id AND t.address IS NULL")?,
                    n("SELECT COUNT(*) FROM bots")?
                );
                assert_eq!(
                    n("SELECT COUNT(*) FROM tool_lists WHERE scope_id IN (SELECT thread_id FROM bots)")?,
                    0
                );
                let broken: i64 =
                    c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                        r.get(0)
                    })?;
                assert_eq!(broken, 0);
                let check: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
                assert_eq!(check, "ok");
                // Trigram FTS finds a Japanese word wherever a substring search does.
                let n = |sql: &str| -> rusqlite::Result<i64> { c.query_row(sql, [], |r| r.get(0)) };
                assert_eq!(
                    n("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"埋め込み\"'")?,
                    n("SELECT COUNT(*) FROM memories WHERE instr(text, '埋め込み') OR instr(title, '埋め込み') OR instr(invalidate_note, '埋め込み')")?
                );
                Ok(())
            })
            .unwrap();
        }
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

    /// A memory's (bot_id, project_id, speaker_id) before S4.
    type Owner = (Option<i64>, Option<i64>, Option<i64>);

    /// What design-crate-split 6.4 checks a real database's S4 against, read before the migration.
    struct S4Before {
        /// Memory id -> its owner.
        memories: std::collections::BTreeMap<i64, Owner>,
        /// Rows a full-text search for `埋め込み` finds.
        found: i64,
        skill_kinds: Vec<(String, i64)>,
        created_by_task: i64,
        events_of_tasks: i64,
        requests_of_projects: i64,
        /// Requests without a thread: all, and those without a bot.
        threadless: (i64, i64),
        /// Bot -> the memory ids its memory tools see (its own, its projects', its speakers').
        seen: Vec<(i64, Vec<i64>)>,
        /// Bot -> the skill ids its conversations see (the global ones and its own).
        skills_seen: Vec<(i64, Vec<i64>)>,
        /// Task with a project -> (bot, project, the skill ids it sees).
        task_skills: Vec<(i64, i64, i64, Vec<i64>)>,
    }

    impl S4Before {
        fn read(c: &Connection) -> Self {
            let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
            let ids = |sql: &str, p: &[i64]| -> Vec<i64> {
                c.prepare(sql)
                    .unwrap()
                    .query_map(rusqlite::params_from_iter(p), |r| r.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            let speaker = super::or_null(c, "memories", "speaker_id").unwrap();
            let memories = c
                .prepare(&format!(
                    "SELECT id, bot_id, project_id, {speaker} FROM memories"
                ))
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let skill_kinds = c
                .prepare("SELECT scope_kind, COUNT(*) FROM skills GROUP BY 1 ORDER BY 1")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let bots = ids("SELECT id FROM bots ORDER BY id", &[]);
            let seen = bots
                .iter()
                .map(|&b| {
                    (
                        b,
                        ids(
                            "SELECT id FROM memories WHERE bot_id = ?1
                               OR project_id IN (SELECT id FROM projects WHERE bot_id = ?1) ORDER BY id",
                            &[b],
                        ),
                    )
                })
                .collect();
            let skills_seen = bots
                .iter()
                .map(|&b| {
                    (
                        b,
                        ids(
                            "SELECT id FROM skills WHERE scope_kind = 'all' OR (scope_kind = 'bot' AND scope_id = ?1)
                             ORDER BY id",
                            &[b],
                        ),
                    )
                })
                .collect();
            let tasks: Vec<(i64, i64, i64)> = c
                .prepare("SELECT id, bot_id, project_id FROM tasks WHERE project_id IS NOT NULL ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let task_skills = tasks
                .into_iter()
                .map(|(t, b, p)| {
                    let seen = ids(
                        "SELECT id FROM skills WHERE scope_kind = 'all' OR (scope_kind = 'bot' AND scope_id = ?1)
                           OR (scope_kind = 'project' AND scope_id = ?2) ORDER BY id",
                        &[b, p],
                    );
                    (t, b, p, seen)
                })
                .collect();
            Self {
                memories,
                found: n("SELECT COUNT(*) FROM memories WHERE instr(text, '埋め込み') OR instr(title, '埋め込み')
                            OR instr(invalidate_note, '埋め込み')"),
                skill_kinds,
                created_by_task: n("SELECT COUNT(*) FROM skills WHERE created_task IS NOT NULL"),
                events_of_tasks: n("SELECT COUNT(*) FROM skill_events WHERE task_id IS NOT NULL"),
                requests_of_projects: n("SELECT COUNT(*) FROM requests WHERE project_id IS NOT NULL
                                          AND (thread_id IS NOT NULL OR bot_id IS NULL)"),
                threadless: (
                    n("SELECT COUNT(*) FROM requests WHERE thread_id IS NULL"),
                    n("SELECT COUNT(*) FROM requests WHERE thread_id IS NULL AND bot_id IS NULL"),
                ),
                seen,
                skills_seen,
                task_skills,
            }
        }

        fn check(&self, db: &super::Db) {
            db.with(|c| {
                let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
                // Each (bot_id, project_id, speaker_id) of before is one (scope_kind, scope_id) now, and back.
                let now: std::collections::BTreeMap<i64, (String, i64)> = c
                    .prepare("SELECT id, scope_kind, scope_id FROM memories")?
                    .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
                    .collect::<rusqlite::Result<_>>()?;
                assert_eq!(
                    now.keys().collect::<Vec<_>>(),
                    self.memories.keys().collect::<Vec<_>>()
                );
                let mut there = std::collections::HashMap::new();
                let mut back = std::collections::HashMap::new();
                for (id, old) in &self.memories {
                    let new = &now[id];
                    assert_eq!(there.entry(*old).or_insert(new.clone()), new, "#{id}");
                    assert_eq!(back.entry(new.clone()).or_insert(*old), old, "#{id}");
                }
                assert_eq!(
                    n("SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"埋め込み\"'"),
                    self.found
                );
                let kinds: Vec<(String, i64)> = c
                    .prepare("SELECT scope_kind, COUNT(*) FROM skills GROUP BY 1 ORDER BY 1")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                assert_eq!(kinds, self.skill_kinds);
                assert_eq!(
                    n("SELECT COUNT(*) FROM skills WHERE created_by_kind = 'task'"),
                    self.created_by_task
                );
                assert_eq!(
                    n("SELECT COUNT(*) FROM skill_events WHERE origin_kind = 'task'"),
                    self.events_of_tasks
                );
                assert_eq!(
                    n("SELECT COUNT(*) FROM requests WHERE scope_kind = 'project'"),
                    self.requests_of_projects
                );
                // A request without a thread (an image, also a task's) keeps its bot.
                assert_eq!(
                    n("SELECT COUNT(*) FROM requests WHERE thread_id IS NULL AND scope_kind = 'bot'"),
                    self.threadless.0 - self.threadless.1
                );
                assert_eq!(
                    n("SELECT COUNT(*) FROM requests WHERE thread_id IS NULL AND scope_kind IS NULL"),
                    0
                );
                Ok(())
            })
            .unwrap();
            // What each bot's memory tools and conversations see, through the scope kinds: as before, and the
            // shared and the speakers' memories (none before S4).
            let dir = tempfile::tempdir().unwrap();
            let core = crate::Core::with_db(
                db.clone(),
                dir.path().to_path_buf(),
                None,
                Arc::new(ioti_router::ScriptedLlm::new([])),
                Arc::new(ioti_router::Catalog::from_models(vec![])),
                Arc::new(ioti_router::AuthStore::in_memory()),
                crate::fallback_runtime(),
            );
            let shared: Vec<i64> = db
                .with(|c| {
                    Ok(
                        c.prepare(
                            "SELECT id FROM memories WHERE scope_kind IN ('all', 'speaker')",
                        )?
                        .query_map([], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?,
                    )
                })
                .unwrap();
            let skills = db.with(|c| crate::skills::list(c)).unwrap();
            let skill_ids = |view: crate::skills::View| -> Vec<i64> {
                let mut v: Vec<i64> = skills
                    .iter()
                    .filter(|s| crate::skills::in_view(s, view))
                    .map(|s| s.id)
                    .collect();
                v.sort_unstable();
                v
            };
            for ((bot, want), (_, skills_want)) in self.seen.iter().zip(&self.skills_seen) {
                let thread_id = crate::bots::get(&core, *bot).unwrap().thread_id;
                let turn = crate::tools::Turn {
                    thread_id,
                    bot_id: *bot,
                    channel: None,
                    speakers: &[],
                };
                let mut got: Vec<i64> = crate::memory::scopes(&core, &turn)
                    .unwrap()
                    .into_iter()
                    .flat_map(|s| crate::memory::list(&core, s, None).unwrap())
                    .map(|m| m.id)
                    .collect();
                got.sort_unstable();
                let mut want = want.clone();
                want.extend(&shared);
                want.sort_unstable();
                want.dedup();
                assert_eq!(got, want, "the memory bot {bot} sees");
                let view = crate::skills::View::of_turn(&core, &turn).unwrap();
                assert_eq!(view, crate::bots::skill_view(*bot));
                assert_eq!(&skill_ids(view), skills_want, "the skills bot {bot} sees");
            }
            for (task, bot, project, want) in &self.task_skills {
                let thread_id = crate::tasks::get(&core, *task).unwrap().thread_id;
                let turn = crate::tools::Turn {
                    thread_id,
                    bot_id: *bot,
                    channel: None,
                    speakers: &[],
                };
                let view = crate::skills::View::of_turn(&core, &turn).unwrap();
                assert_eq!((view.bot, view.project), (Some(*bot), Some(*project)));
                assert_eq!(&skill_ids(view), want, "the skills task {task} sees");
            }
        }
    }

    #[test]
    fn skill_events_get_the_full_action_list_and_keep_their_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        // The task #100 shape: few actions.
        let old = include_str!("../schema/50_skills.sql")
            .replace(
                "CHECK (action IN ('created','patched','merged','archived','restored','reverted','promoted',\n    'purged','external_changed','renamed','stale'))",
                "CHECK (action IN ('created','patched','promoted','reverted','external_changed'))",
            );
        assert!(old.contains(
            "CHECK (action IN ('created','patched','promoted','reverted','external_changed'))"
        ));
        conn.execute_batch(include_str!("../schema/00_core.sql"))
            .unwrap();
        conn.execute_batch(include_str!("../schema/10_bots.sql"))
            .unwrap();
        conn.execute_batch(&old).unwrap();
        conn.execute_batch(
            "INSERT INTO skills(id, kind, scope_kind, scope_id, name, dir, created_at) VALUES (1, 'shared', 'all', 0, 's', '/s', 0);
             INSERT INTO skill_events(id, ts, skill_id, name, action, actor) VALUES (7, 1, 1, 's', 'created', 'user');
             INSERT INTO skill_versions(event_id, skill_id, rel_path, existed) VALUES (7, 1, 'SKILL.md', 0);",
        )
        .unwrap();
        let db = super::Db::init(conn).unwrap();
        db.with(|c| {
            let sql: String = c.query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'skill_versions'",
                [],
                |r| r.get(0),
            )?;
            assert!(sql.contains("REFERENCES skill_events(id)"), "{sql}");
            assert!(!super::has_table(c, "skill_events_v1")?);
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM skill_versions v JOIN skill_events e ON e.id = v.event_id",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 1);
            c.execute(
                "INSERT INTO skill_events(ts, skill_id, name, action, actor) VALUES (2, 1, 's', 'archived', 'curator')",
                [],
            )?;
            let idx: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'skill_events_skill' AND tbl_name = 'skill_events'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(idx, 1);
            Ok(())
        })
        .unwrap();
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

    /// Indexes made with the unicode61 tokenizer are rebuilt as trigram ones with the rows they held, so
    /// Japanese words match; a second open leaves them alone.
    #[test]
    fn fts_indexes_become_trigram() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let msg = ioti_router::Message::User {
            content: vec![ioti_router::Content::Text {
                text: "ヒートマップの色を直したい".into(),
            }],
            timestamp: 1,
        };
        super::Db::open(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DROP TABLE memories_fts; DROP TABLE events_fts;
                 CREATE VIRTUAL TABLE memories_fts USING fts5(text, title, invalidate_note, content='memories', content_rowid='id');
                 CREATE VIRTUAL TABLE events_fts USING fts5(text, content='', contentless_delete=1);
                 INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'p/m', 0);
                 INSERT INTO threads(id, bot_id, epoch, created_at) VALUES (1, 1, 0, 0);
                 INSERT INTO memories(id, scope_kind, scope_id, visibility, title, text, created_at, updated_at)
                   VALUES (4, 'bot', 1, 'indexed', 'SK の設計', '埋め込みで記憶を探す', 0, 0);
                 INSERT INTO events(id, thread_id, epoch, kind, body, created_at)
                   VALUES (6, 1, 0, 'summary', '{\"text\":\"埋め込みの話をした\"}', 0);
                 INSERT INTO events_fts(rowid, text) VALUES (6, '埋め込みの話をした');",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events(id, thread_id, epoch, kind, body, created_at) VALUES (7, 1, 0, 'message', ?1, 0)",
                [serde_json::to_string(&msg).unwrap()],
            )
            .unwrap();
            let old: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH '\"埋め込み\"'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(old, 0, "unicode61 takes the sentence for one word");
        }
        for _ in 0..2 {
            let db = super::Db::open(&path).unwrap();
            db.with(|c| {
                let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
                assert_eq!(
                    n("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('memories_fts', 'events_fts') AND sql LIKE '%trigram%'"),
                    2
                );
                assert_eq!(
                    n("SELECT rowid FROM memories_fts WHERE memories_fts MATCH '\"埋め込み\"'"),
                    4
                );
                assert_eq!(
                    n("SELECT rowid FROM events_fts WHERE events_fts MATCH '\"埋め込み\"'"),
                    6
                );
                assert_eq!(
                    n("SELECT rowid FROM events_fts WHERE events_fts MATCH '\"ヒートマップ\"'"),
                    7
                );
                assert_eq!(n("SELECT COUNT(*) FROM events_fts"), 2, "indexed once");
                Ok(())
            })
            .unwrap();
        }
    }
}
