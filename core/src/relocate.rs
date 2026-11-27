//! OWNER: Core. One-time copy of the app data to a new data dir after the app identifier changed.
//!
//! The old dir is never written to: the database is read through the SQLite backup API (WAL included)
//! and files are copied. Everything is built in `<new>.migrating` and renamed to `<new>` as the last
//! step, so a failure leaves no half-filled new dir and the caller keeps running on the old one.
//!
//! Task worktrees are not moved: `tasks.worktree` keeps its path (under the old Caches dir), and only
//! tasks created later use the new root.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;

use crate::prefix;

const DB: &str = "harness.db";
/// Written into the new dir; its presence (or a database there) means the copy is done.
pub const MARKER: &str = "relocated.json";

#[derive(Debug, Serialize)]
pub struct Summary {
    pub from: PathBuf,
    pub to: PathBuf,
    pub at_ms: i64,
    pub files: u64,
    pub bytes: u64,
    /// Top-level entries of the old dir that were left behind.
    pub skipped: Vec<String>,
    /// `table.column` -> rows whose paths were rewritten.
    pub rewritten: BTreeMap<String, usize>,
    /// What the caller's own step reported (e.g. copied Keychain accounts).
    pub extra: Vec<String>,
}

/// Whether `run` would copy: the old dir has a database and the new one has neither database nor marker.
pub fn needed(old: &Path, new: &Path) -> bool {
    old.join(DB).is_file() && !new.join(DB).exists() && !new.join(MARKER).exists()
}

/// Copies `old` to `new` when `needed`, rewriting absolute paths below `old` in the database copy.
/// `extra` runs after the data is staged and before it is put in place; its error fails the whole
/// relocation. `Ok(None)`: nothing to do. `Err`: `new` was not created; keep using `old`.
pub fn run(
    old: &Path,
    new: &Path,
    extra: impl FnOnce() -> anyhow::Result<Vec<String>>,
) -> anyhow::Result<Option<Summary>> {
    if !needed(old, new) {
        return Ok(None);
    }
    let mut name = new.file_name().context("new data dir")?.to_os_string();
    name.push(".migrating");
    let stage = new.with_file_name(name);
    let done = stage_and_install(old, new, &stage, extra);
    if done.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    done.map(Some)
}

fn stage_and_install(
    old: &Path,
    new: &Path,
    stage: &Path,
    extra: impl FnOnce() -> anyhow::Result<Vec<String>>,
) -> anyhow::Result<Summary> {
    let (from, to) = (prefix_of(old)?, prefix_of(new)?);
    if stage.exists() {
        std::fs::remove_dir_all(stage).context("removing a leftover staging dir")?;
    }
    std::fs::create_dir_all(stage)?;

    let mut skipped = Vec::new();
    let (mut files, mut bytes) = (0, 0);
    for entry in std::fs::read_dir(old)? {
        let entry = entry?;
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        // The live database goes through the backup API. Other `harness.db*` files are manual
        // backups, `worktrees` is a retired dir and `wt` holds git worktrees, which stay where they are.
        if lossy.starts_with(DB) || lossy == "worktrees" || lossy == "wt" || lossy == MARKER {
            if !matches!(&*lossy, "harness.db" | "harness.db-wal" | "harness.db-shm") {
                skipped.push(lossy.into_owned());
            }
            continue;
        }
        let (f, b) = copy_tree(&entry.path(), &stage.join(&name))
            .with_context(|| format!("copying {}", entry.path().display()))?;
        files += f;
        bytes += b;
    }
    skipped.sort();

    let rewritten =
        copy_db(&old.join(DB), &stage.join(DB), &from, &to).context("copying the database")?;
    files += 1;
    bytes += std::fs::metadata(stage.join(DB))?.len();

    let extra = extra()?;
    let summary = Summary {
        from: old.to_path_buf(),
        to: new.to_path_buf(),
        at_ms: crate::now_ms(),
        files,
        bytes,
        skipped,
        rewritten,
        extra,
    };
    std::fs::write(stage.join(MARKER), serde_json::to_vec_pretty(&summary)?)?;
    // An empty dir someone created in the meantime is fine; anything else makes the rename fail.
    let _ = std::fs::remove_dir(new);
    std::fs::rename(stage, new)
        .with_context(|| format!("moving the staged copy to {}", new.display()))?;
    Ok(summary)
}

/// `<dir>/`, the prefix of every absolute path below `dir`.
fn prefix_of(dir: &Path) -> anyhow::Result<String> {
    let s = dir
        .to_str()
        .with_context(|| format!("{} is not UTF-8", dir.display()))?;
    Ok(format!("{}/", s.trim_end_matches('/')))
}

/// Recursive copy keeping permissions and symlinks; returns (files, bytes). Sockets and the like are skipped.
pub fn copy_tree(src: &Path, dst: &Path) -> anyhow::Result<(u64, u64)> {
    let kind = std::fs::symlink_metadata(src)?.file_type();
    if kind.is_symlink() {
        #[cfg(unix)]
        std::os::unix::fs::symlink(std::fs::read_link(src)?, dst)?;
        Ok((0, 0))
    } else if kind.is_dir() {
        std::fs::create_dir_all(dst)?;
        let (mut files, mut bytes) = (0, 0);
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let (f, b) = copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
            files += f;
            bytes += b;
        }
        Ok((files, bytes))
    } else if kind.is_file() {
        Ok((1, std::fs::copy(src, dst)?))
    } else {
        Ok((0, 0))
    }
}

/// Snapshot of `src` (read-only, WAL included) into `dst`, then the path rewrite and an integrity check.
/// `dst` ends as a single checkpointed file.
fn copy_db(
    src: &Path,
    dst: &Path,
    from: &str,
    to: &str,
) -> anyhow::Result<BTreeMap<String, usize>> {
    let source = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    source.busy_timeout(Duration::from_secs(10))?;
    let mut copy = Connection::open(dst)?;
    rusqlite::backup::Backup::new(&source, &mut copy)?.run_to_completion(
        4096,
        Duration::ZERO,
        None,
    )?;
    drop(source);

    let tx = copy.transaction()?;
    let rewritten = rewrite_paths(&tx, from, to)?;
    tx.commit()?;
    let check: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if check != "ok" {
        bail!("integrity check of the copy: {check}");
    }
    copy.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    copy.close().map_err(|(_, e)| e)?;
    Ok(rewritten)
}

/// Replaces `from` with `to` in every text column of every ordinary table. `tasks.worktree` is kept
/// (worktrees do not move), full-text indexes follow, and prefix snapshot hashes are recomputed.
fn rewrite_paths(c: &Connection, from: &str, to: &str) -> anyhow::Result<BTreeMap<String, usize>> {
    let strings = |sql: &str| -> anyhow::Result<Vec<String>> {
        let mut st = c.prepare(sql)?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let tables = strings(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND sql NOT LIKE 'CREATE VIRTUAL%'",
    )?;
    let virtuals = strings(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND sql LIKE 'CREATE VIRTUAL%'",
    )?;
    let has = |t: &str| tables.iter().any(|x| x == t);
    let mut out = BTreeMap::new();

    // Hashes are per block text: map each block's old hash to its new one before the text changes.
    if has("prefix_snapshots") {
        let mut st = c.prepare(
            "SELECT thread_id, blocks, hashes FROM prefix_snapshots WHERE instr(blocks, ?1) > 0",
        )?;
        let rows: Vec<(i64, String, String)> = st
            .query_map([from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (thread_id, blocks, hashes) in rows {
            let (Ok(blocks), Ok(mut hashes)) = (
                serde_json::from_str::<Vec<ioti_router::SystemBlock>>(&blocks),
                serde_json::from_str::<BTreeMap<String, String>>(&hashes),
            ) else {
                continue;
            };
            for b in &blocks {
                let (before, after) = (
                    prefix::hash(&b.text),
                    prefix::hash(&b.text.replace(from, to)),
                );
                for h in hashes.values_mut().filter(|h| **h == before) {
                    *h = after.clone();
                }
            }
            c.execute(
                "UPDATE prefix_snapshots SET hashes = ?2 WHERE thread_id = ?1",
                params![thread_id, serde_json::to_string(&hashes)?],
            )?;
        }
    }

    // events_fts is contentless: the rewritten events are indexed again below.
    let reindex: Vec<i64> = if has("events") && virtuals.iter().any(|v| v == "events_fts") {
        let mut st = c.prepare("SELECT id FROM events WHERE instr(body, ?1) > 0")?;
        st.query_map([from], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };

    for table in &tables {
        // Shadow tables of a virtual table (`events_fts_data`, ...).
        if virtuals.iter().any(|v| table.starts_with(&format!("{v}_"))) {
            continue;
        }
        let ident = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        let columns = {
            let mut st = c.prepare("SELECT name FROM pragma_table_info(?1)")?;
            st.query_map([table], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for column in columns {
            if (table.as_str(), column.as_str()) == ("tasks", "worktree") {
                continue;
            }
            let (t, col) = (ident(table), ident(&column));
            let n = c.execute(
                &format!(
                    "UPDATE {t} SET {col} = replace({col}, ?1, ?2) WHERE typeof({col}) = 'text' AND instr({col}, ?1) > 0"
                ),
                params![from, to],
            )?;
            if n > 0 {
                out.insert(format!("{table}.{column}"), n);
            }
        }
    }

    for id in reindex {
        let (kind, body): (String, String) =
            c.query_row("SELECT kind, body FROM events WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        // An event the indexer cannot read keeps its old index entry.
        let Ok(text) = crate::forget::index_text(&kind, &body) else {
            continue;
        };
        c.execute("DELETE FROM events_fts WHERE rowid = ?1", [id])?;
        c.execute(
            "INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)",
            params![id, text],
        )?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    struct Fixture {
        _tmp: tempfile::TempDir,
        old: PathBuf,
        new: PathBuf,
        /// Kept open like a database whose WAL was never checkpointed.
        db: Db,
    }

    fn text(db: &Db, sql: &str) -> String {
        db.with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    }

    fn count(db: &Db, sql: &str) -> i64 {
        db.with(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    }

    fn message(text: &str) -> String {
        serde_json::to_string(&ioti_router::Message::User {
            content: vec![ioti_router::Content::Text { text: text.into() }],
            timestamp: 0,
        })
        .unwrap()
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let support = tmp.path().join("Application Support");
        let (old, new) = (support.join("com.old.app"), support.join("net.new.app"));
        std::fs::create_dir_all(old.join("bots/3")).unwrap();
        std::fs::create_dir_all(old.join("tool-outputs/7")).unwrap();
        std::fs::create_dir_all(old.join("wt/1/2")).unwrap();
        std::fs::write(old.join("USER.md"), "- likes tea\n").unwrap();
        std::fs::write(old.join("bots/3/SOUL.md"), "calm").unwrap();
        std::fs::write(old.join("tool-outputs/7/c1.txt"), "spilled").unwrap();
        std::fs::write(old.join("harness.db.bak-pre-x"), "manual backup").unwrap();
        std::fs::write(old.join("auth.json"), "{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let secret = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(old.join("auth.json"), secret).unwrap();
            std::os::unix::fs::symlink("SOUL.md", old.join("bots/3/link")).unwrap();
        }

        let db = Db::open(&old.join(DB)).unwrap();
        let o = old.to_str().unwrap().to_string();
        let block = format!("USER.md is at {o}/USER.md");
        let blocks = serde_json::to_string(&vec![
            ioti_router::SystemBlock {
                text: "role".into(),
                cache: None,
            },
            ioti_router::SystemBlock {
                text: block.clone(),
                cache: None,
            },
        ])
        .unwrap();
        let hashes =
            serde_json::json!({ "system": prefix::hash("role"), "user": prefix::hash(&block) });
        db.with(|c| {
            c.execute_batch(
                "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'p/m', 0);
                 INSERT INTO threads(id, bot_id, created_at) VALUES (1, 1, 0); UPDATE bots SET thread_id = 1 WHERE id = 1;",
            )?;
            for (id, body) in [
                (1, message(&format!("Full output saved to {o}/tool-outputs/7/c1.txt. zebra"))),
                (2, message(&format!("the data dir {o} itself, and elsewhere/{o}x"))),
            ] {
                c.execute(
                    "INSERT INTO events(id, thread_id, epoch, kind, body, created_at) VALUES (?1, 1, 0, 'message', ?2, 0)",
                    params![id, body],
                )?;
                let text = crate::forget::index_text("message", &body)?;
                c.execute("INSERT INTO events_fts(rowid, text) VALUES (?1, ?2)", params![id, text])?;
            }
            c.execute(
                "INSERT INTO tasks(id, bot_id, thread_id, title, model, created_at, updated_at, worktree, note)
                 VALUES (1, 1, 1, 't', 'p/m', 0, 0, ?1, ?2)",
                params![format!("{o}/wt/1/2"), format!("see {o}/bots/3/notes.md")],
            )?;
            c.execute(
                "INSERT INTO memories(id, scope_kind, scope_id, visibility, text, created_at, updated_at) VALUES (1, 'bot', 1, 'pinned', ?1, 0, 0)",
                [format!("profile lives in {o}/USER.md")],
            )?;
            c.execute(
                "INSERT INTO prefix_snapshots(thread_id, epoch, blocks, hashes) VALUES (1, 0, ?1, ?2)",
                params![blocks, hashes.to_string()],
            )?;
            Ok(())
        })
        .unwrap();
        assert!(old.join("harness.db-wal").metadata().unwrap().len() > 0);
        Fixture {
            _tmp: tmp,
            old,
            new,
            db,
        }
    }

    #[test]
    fn copies_the_data_and_rewrites_paths_once() {
        let f = fixture();
        let (o, n) = (f.old.to_str().unwrap(), f.new.to_str().unwrap());
        let before = text(&f.db, "SELECT group_concat(body, '|') FROM events");

        let s = run(&f.old, &f.new, || Ok(vec!["keychain: credentials".into()]))
            .unwrap()
            .expect("relocation runs");
        assert_eq!(s.skipped, ["harness.db.bak-pre-x", "wt"]);
        assert_eq!(s.extra, ["keychain: credentials"]);
        assert_eq!(s.rewritten["events.body"], 1);
        assert_eq!(s.rewritten["memories.text"], 1);
        assert_eq!(s.rewritten["prefix_snapshots.blocks"], 1);
        assert_eq!(s.rewritten["tasks.note"], 1);
        assert!(!s.rewritten.contains_key("tasks.worktree"));

        // Files: copied with their mode, symlinks kept, no staging dir, no WAL, backups and worktrees left.
        assert_eq!(
            std::fs::read_to_string(f.new.join("USER.md")).unwrap(),
            "- likes tea\n"
        );
        assert_eq!(
            std::fs::read_to_string(f.new.join("bots/3/SOUL.md")).unwrap(),
            "calm"
        );
        assert_eq!(
            std::fs::read_to_string(f.new.join("tool-outputs/7/c1.txt")).unwrap(),
            "spilled"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = f
                .new
                .join("auth.json")
                .metadata()
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(
                std::fs::read_link(f.new.join("bots/3/link")).unwrap(),
                Path::new("SOUL.md")
            );
        }
        let names: Vec<String> = std::fs::read_dir(&f.new)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for gone in ["harness.db.bak-pre-x", "wt", "harness.db-wal"] {
            assert!(!names.iter().any(|x| x == gone), "{names:?}");
        }
        assert!(f.new.join(MARKER).is_file());
        assert!(!f.new.with_file_name("net.new.app.migrating").exists());

        // The copy opens as a normal database (schema migrations included) with the paths rewritten.
        let db = Db::open(&f.new.join(DB)).unwrap();
        let body = text(&db, "SELECT body FROM events WHERE id = 1");
        assert!(
            body.contains(&format!("{n}/tool-outputs/7/c1.txt")) && !body.contains(o),
            "{body}"
        );
        // Only paths below the old dir change: the bare dir and a longer name stay.
        assert_eq!(
            text(&db, "SELECT body FROM events WHERE id = 2"),
            message(&format!("the data dir {o} itself, and elsewhere/{o}x"))
        );
        assert_eq!(
            text(&db, "SELECT worktree FROM tasks"),
            format!("{o}/wt/1/2")
        );
        assert_eq!(
            text(&db, "SELECT note FROM tasks"),
            format!("see {n}/bots/3/notes.md")
        );
        assert_eq!(
            text(&db, "SELECT text FROM memories"),
            format!("profile lives in {n}/USER.md")
        );
        // Full-text indexes follow the new text.
        let hits = |q: &str| {
            count(
                &db,
                &format!("SELECT count(*) FROM events_fts WHERE events_fts MATCH '{q}'"),
            )
        };
        assert_eq!(
            (
                hits("zebra"),
                hits("\"net.new.app\""),
                hits("\"com.old.app\"")
            ),
            (1, 1, 1)
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM memories_fts WHERE memories_fts MATCH '\"net.new.app\"'"
            ),
            1
        );
        // The snapshot's hashes match its rewritten blocks.
        let blocks: Vec<ioti_router::SystemBlock> =
            serde_json::from_str(&text(&db, "SELECT blocks FROM prefix_snapshots")).unwrap();
        assert_eq!(blocks[1].text, format!("USER.md is at {n}/USER.md"));
        let hashes: BTreeMap<String, String> =
            serde_json::from_str(&text(&db, "SELECT hashes FROM prefix_snapshots")).unwrap();
        assert_eq!(hashes["system"], prefix::hash("role"));
        assert_eq!(hashes["user"], prefix::hash(&blocks[1].text));
        assert_eq!(text(&db, "PRAGMA integrity_check"), "ok");

        // The old dir is untouched and still usable.
        assert_eq!(
            text(&f.db, "SELECT group_concat(body, '|') FROM events"),
            before
        );
        assert!(f.old.join("harness.db.bak-pre-x").is_file() && f.old.join("wt/1/2").is_dir());
        assert_eq!(
            std::fs::read_to_string(f.old.join("USER.md")).unwrap(),
            "- likes tea\n"
        );

        // Once only: later starts do nothing, even when the old dir has changed since.
        std::fs::write(f.old.join("USER.md"), "changed later").unwrap();
        assert!(!needed(&f.old, &f.new));
        assert!(
            run(&f.old, &f.new, || panic!("must not run"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            std::fs::read_to_string(f.new.join("USER.md")).unwrap(),
            "- likes tea\n"
        );
    }

    #[test]
    fn a_failure_leaves_no_new_dir_and_the_old_one_intact() {
        let f = fixture();
        let err = run(&f.old, &f.new, || bail!("keychain denied")).unwrap_err();
        assert_eq!(err.to_string(), "keychain denied");
        assert!(!f.new.exists() && !f.new.with_file_name("net.new.app.migrating").exists());
        assert_eq!(count(&f.db, "SELECT count(*) FROM events"), 2);
        // The next start tries again, over an empty dir someone created meanwhile too.
        std::fs::create_dir_all(&f.new).unwrap();
        assert!(needed(&f.old, &f.new));
        assert!(run(&f.old, &f.new, || Ok(Vec::new())).unwrap().is_some());
        assert_eq!(
            count(
                &Db::open(&f.new.join(DB)).unwrap(),
                "SELECT count(*) FROM events"
            ),
            2
        );
    }

    #[test]
    fn a_broken_database_fails_instead_of_starting_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(
            old.join(DB),
            "not a database, but long enough to be read as one".repeat(100),
        )
        .unwrap();
        std::fs::write(old.join("USER.md"), "x").unwrap();
        assert!(run(&old, &new, || Ok(Vec::new())).is_err());
        assert!(!new.exists() && !tmp.path().join("new.migrating").exists());
    }

    #[test]
    fn nothing_to_do_without_old_data_or_with_new_data() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        // Fresh install.
        assert!(
            run(&old, &new, || panic!("must not run"))
                .unwrap()
                .is_none()
        );
        assert!(!new.exists());
        // The new dir already has a database: never overwritten.
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        drop(Db::open(&old.join(DB)).unwrap());
        std::fs::write(new.join(DB), "mine").unwrap();
        assert!(
            run(&old, &new, || panic!("must not run"))
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read_to_string(new.join(DB)).unwrap(), "mine");
    }

    /// Dry run on real data; the source is only read:
    /// `HARNESS_RELOCATE_FROM=<old data dir> cargo test -p ioti-core -- --ignored --nocapture real_data`.
    #[test]
    #[ignore]
    fn real_data() {
        let old =
            PathBuf::from(std::env::var("HARNESS_RELOCATE_FROM").expect("HARNESS_RELOCATE_FROM"));
        let tmp = tempfile::tempdir().unwrap();
        let new = tmp.path().join("Application Support/net.udama.ioti");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        let started = std::time::Instant::now();
        let s = run(&old, &new, || Ok(Vec::new())).unwrap().unwrap();
        println!(
            "{} in {:?}",
            serde_json::to_string_pretty(&s).unwrap(),
            started.elapsed()
        );
        let (src, db) = (
            Connection::open_with_flags(old.join(DB), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap(),
            Db::open(&new.join(DB)).unwrap(),
        );
        for table in [
            "bots", "threads", "events", "memories", "tasks", "settings", "requests",
        ] {
            let sql = format!("SELECT count(*) FROM {table}");
            let was: i64 = src.query_row(&sql, [], |r| r.get(0)).unwrap();
            println!("{table}: {was} -> {}", count(&db, &sql));
            assert!(count(&db, &sql) >= was.min(1), "{table}");
        }
        let left = count(
            &db,
            &format!(
                "SELECT count(*) FROM events WHERE instr(body, '{}') > 0",
                prefix_of(&old).unwrap()
            ),
        );
        assert_eq!(left, 0);
        assert_eq!(text(&db, "PRAGMA integrity_check"), "ok");
    }
}
