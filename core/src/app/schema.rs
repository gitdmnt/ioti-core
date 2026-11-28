//! OWNER: CoreBots. The ioti app's tables (design-crate-split 6.1) and the migrations of the databases only the app's
//! users have (6.2: M12, M16, U1, the legacy roles, the draft reports, and S4's routines and queued inputs, which
//! pointed at its bots). S8 moves it to src-tauri with the SQL files it names.

use rusqlite::Connection;

use crate::db::{Schema, copy_columns, has_column, has_table, s4_set_aside};

pub(crate) const SCHEMA: Schema = Schema {
    name: "ioti",
    before,
    sql: &[
        include_str!("../../schema/10_bots.sql"),
        include_str!("../../schema/20_projects.sql"),
        include_str!("../../schema/35_notify.sql"),
        include_str!("../../schema/40_forget.sql"),
        include_str!("../../schema/55_task_skills.sql"),
    ],
    added_columns: ADDED_COLUMNS,
    migrate,
};

/// The columns added after a table first shipped, to the app's tables and, for `threads.bot_id`, to core's.
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    // Sidebar order; 0 = not yet assigned (set to the id, the former order, right after the migration).
    ("bots", "sort_order", "INTEGER NOT NULL DEFAULT 0"),
    ("bots", "tools_tasks_only", "INTEGER NOT NULL DEFAULT 0"),
    (
        "bots",
        "memory_consolidate_pending",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("tasks", "role", "TEXT"),
    ("tasks", "effort", "TEXT"),
    ("bots", "model_roles", "TEXT"),
    ("tasks", "started_at", "INTEGER"),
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
    (
        "projects",
        "skills_repo_autofix",
        "INTEGER NOT NULL DEFAULT 1",
    ),
    // U1 (design-thread-unification 3.3): the bot a thread belongs to is the app's column on core's table (no
    // CREATE has it); a bot points at its default conversation, a forget job and a skill review at their work threads.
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

/// The tables set aside before the transaction: M16's projects and threads, U1's threads, S4's routines and queued
/// inputs.
fn before(conn: &Connection) -> anyhow::Result<()> {
    m16_set_aside(conn)?;
    u1_set_aside(conn)?;
    s4_set_aside(conn, &["routines", "queued_inputs"])
}

fn migrate(conn: &Connection) -> anyhow::Result<()> {
    m16_copy(conn)?;
    drop_draft_reports(conn)?;
    // The first SK-P1 marked reviews that might write a task's worktree; nothing writes one now.
    if has_column(conn, "skill_reviews", "in_turn")? {
        conn.execute_batch("ALTER TABLE skill_reviews DROP COLUMN in_turn")?;
    }
    conn.execute_batch("UPDATE bots SET sort_order = id WHERE sort_order = 0")?;
    crate::roles::migrate_legacy(conn)?;
    crate::roles::migrate_own_effort(conn)?;
    crate::reports::migrate_m12(conn)?;
    m16_drop_issues(conn)?;
    u1_copy(conn)?;
    s4_copy_to_threads(conn)?;
    s6_fill_origins(conn)
}

/// S6: core no longer reads the app's tables to infer the origin of a user row stored without one (`thread::events`),
/// so such rows (before `events.origin`, and compaction tails) get the origin it used to infer: a task's thread `bot`,
/// a channel's its platform, a bot's default conversation `human`, else `system`, unless a note or a system input.
fn s6_fill_origins(conn: &Connection) -> anyhow::Result<()> {
    let rows: Vec<(i64, String, String)> = conn
        .prepare(
            "SELECT e.id, e.body,
               CASE WHEN EXISTS (SELECT 1 FROM tasks WHERE thread_id = t.id) THEN 'bot'
                    WHEN t.platform IS NOT NULL THEN t.platform
                    WHEN EXISTS (SELECT 1 FROM bots WHERE thread_id = t.id) THEN 'human'
                    ELSE 'system' END
             FROM events e JOIN threads t ON t.id = e.thread_id
             WHERE e.origin IS NULL AND e.kind = 'message' AND json_extract(e.body, '$.role') = 'user'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, body, source) in rows {
        let Ok(msg) = serde_json::from_str(&body) else {
            continue;
        };
        conn.execute(
            "UPDATE events SET origin = ?1 WHERE id = ?2",
            rusqlite::params![crate::thread::infer_origin(&source, &msg), id],
        )?;
    }
    Ok(())
}

/// Settings of the removed issue scheduler and worker, GitHub issue sync and needs_input escalation.
const REMOVED_SETTINGS: &[&str] = &[
    "max_concurrent_issues",
    "github_sync_interval_secs",
    "fallback_models",
    "escalate_after_min",
];

/// M16 (issues removed, projects slimmed): `projects` loses the worker columns and `threads` loses `issue_id`.
/// A column that is part of a foreign key cannot be dropped, so the old tables are set aside as `*_m15` and
/// the schema creates the new ones; `m16_copy` then moves the rows over.
///
/// Runs before the migration transaction because it needs foreign keys off: with them on, a rename
/// rewrites the `REFERENCES` of every child table (tasks, events, memories, ...) to follow the old table.
/// Each rename is atomic, and `m16_copy` keys on the `*_m15` tables, so a crash in between is finished by
/// the next start.
pub(crate) fn m16_set_aside(conn: &Connection) -> anyhow::Result<()> {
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
pub(crate) fn u1_set_aside(conn: &Connection) -> anyhow::Result<()> {
    if !has_column(conn, "threads", "kind")? || has_table(conn, "threads_u1")? {
        return Ok(());
    }
    conn.pragma_update(None, "foreign_keys", false)?;
    conn.pragma_update(None, "legacy_alter_table", true)?;
    let renamed = conn.execute_batch("ALTER TABLE threads RENAME TO threads_u1");
    conn.pragma_update(None, "legacy_alter_table", false)?;
    Ok(renamed?)
}

/// The tool list of a `chat` place as U1 wrote it: the tools a Discord channel started with then.
const U1_CHAT: &[&str] = &[
    "memory_add",
    "memory_get",
    "memory_remove",
    "memory_search",
    "memory_update",
    "skill",
    "web_fetch",
    "web_search",
];

/// Moves the rows of `threads_u1` (ids, epochs, owners kept) with their place into the new threads, writes the
/// default conversations into `bots.thread_id`, empties skill review threads and drops forget threads (there is
/// no row pointing at them before U1), then drops `places` and `threads_u1`. Runs after the added columns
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
    let mut chat: Vec<&str> = U1_CHAT.to_vec();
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
