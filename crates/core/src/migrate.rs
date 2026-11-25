//! One-time moves away from the misspelled "herness" names (app identifier `com.naot.myherness`,
//! `herness.db`). ponytail: drop this module once every install has started a harness build once.

use std::io;
use std::path::Path;

use crate::Core;

/// Data dir name of the old app identifier.
pub const OLD_IDENTIFIER: &str = "com.naot.myherness";
pub const OLD_DB: &str = "herness.db";
pub const DB: &str = "harness.db";

#[derive(Debug, PartialEq, Eq)]
pub enum DirMigration {
    /// No old dir (or only the symlink a previous migration left).
    Nothing,
    /// `old` was renamed to `new`.
    Moved,
    /// Both hold data: `new` wins and `old` is left alone.
    BothExist,
}

/// Moves the old app data dir to `new` before anything opens it. An empty `new` (created by a
/// plugin before setup ran) counts as missing. After the move, `old` becomes a symlink to `new`
/// so absolute paths already written into transcripts, prompt snapshots and running shells keep
/// resolving.
pub fn migrate_data_dir(old: &Path, new: &Path) -> io::Result<DirMigration> {
    let Ok(meta) = std::fs::symlink_metadata(old) else {
        return Ok(DirMigration::Nothing);
    };
    if !meta.is_dir() {
        return Ok(DirMigration::Nothing);
    }
    if new.exists() {
        if std::fs::read_dir(new)?.next().is_some() {
            return Ok(DirMigration::BothExist);
        }
        std::fs::remove_dir(new)?;
    }
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(old, new)?;
    #[cfg(unix)]
    if let Err(e) = std::os::unix::fs::symlink(new, old) {
        tracing::warn!("could not link {} -> {}: {e}", old.display(), new.display());
    }
    Ok(DirMigration::Moved)
}

/// Renames `herness.db` (and its -wal/-shm) to `harness.db` in `dir`. The WAL files move first, so
/// an interrupted run is finished by the next one without separating the DB from its WAL.
/// Returns whether anything moved.
pub fn migrate_db_file(dir: &Path) -> io::Result<bool> {
    let old = dir.join(OLD_DB);
    if !old.exists() {
        return Ok(false);
    }
    let new = dir.join(DB);
    if new.exists() {
        tracing::warn!(
            "both {OLD_DB} and {DB} exist in {}; using {DB}",
            dir.display()
        );
        return Ok(false);
    }
    for suffix in ["-wal", "-shm"] {
        let o = dir.join(format!("{OLD_DB}{suffix}"));
        if o.exists() {
            std::fs::rename(&o, dir.join(format!("{DB}{suffix}")))?;
        }
    }
    std::fs::rename(&old, &new)?;
    Ok(true)
}

/// Rewrites absolute paths under `old_dir` stored in the DB (`issues.worktree`, `projects.path`) to
/// `core.data_dir`, and points git at the moved worktrees. Idempotent. Free text (events, memories,
/// prompt snapshots) is left as is: the symlink from `migrate_data_dir` keeps those paths valid.
pub fn rewrite_data_dir_paths(core: &Core, old_dir: &Path) -> anyhow::Result<()> {
    let old = old_dir.to_string_lossy().into_owned();
    let new = core.data_dir.to_string_lossy().into_owned();
    if old == new {
        return Ok(());
    }
    let under = |c: &str| format!("substr({c}, 1, length(?1) + 1) = ?1 || '/'");
    let moved_to = |c: &str| format!("?2 || substr({c}, length(?1) + 1)");
    // (repo, new worktree path) for every rewritten worktree.
    let moved = core.db.with(|c| {
        let mut st = c.prepare(&format!(
            "SELECT p.path, {} FROM issues i JOIN projects p ON p.id = i.project_id WHERE {}",
            moved_to("i.worktree"),
            under("i.worktree"),
        ))?;
        let moved = st
            .query_map((&old, &new), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (table, col) in [("issues", "worktree"), ("projects", "path")] {
            c.execute(
                &format!(
                    "UPDATE {table} SET {col} = {} WHERE {}",
                    moved_to(col),
                    under(col)
                ),
                (&old, &new),
            )?;
        }
        Ok(moved)
    })?;
    for (repo, wt) in moved {
        let repo = match repo.strip_prefix(&format!("{old}/")) {
            Some(rest) => format!("{new}/{rest}"),
            None => repo,
        };
        if Path::new(&wt).is_dir()
            && let Err(e) = crate::worker::git(Path::new(&repo), &["worktree", "repair", &wt])
        {
            tracing::warn!("git worktree repair {wt}: {e:#}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path, s: &str) {
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn moves_old_dir_and_leaves_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        std::fs::create_dir_all(old.join("bots/1")).unwrap();
        touch(&old.join("auth.json"), "{}");

        assert_eq!(migrate_data_dir(&old, &new).unwrap(), DirMigration::Moved);
        assert_eq!(
            std::fs::read_to_string(new.join("auth.json")).unwrap(),
            "{}"
        );
        assert!(new.join("bots/1").is_dir());
        assert!(std::fs::symlink_metadata(&old).unwrap().is_symlink());
        assert!(old.join("bots/1").is_dir(), "old paths still resolve");
        // Second start: the symlink is not mistaken for data.
        assert_eq!(migrate_data_dir(&old, &new).unwrap(), DirMigration::Nothing);
    }

    #[test]
    fn empty_new_dir_counts_as_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        touch(&old.join("x"), "1");
        assert_eq!(migrate_data_dir(&old, &new).unwrap(), DirMigration::Moved);
        assert!(new.join("x").exists());
    }

    #[test]
    fn both_dirs_with_data_keep_new() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        touch(&old.join("x"), "old");
        touch(&new.join("x"), "new");
        assert_eq!(
            migrate_data_dir(&old, &new).unwrap(),
            DirMigration::BothExist
        );
        assert_eq!(std::fs::read_to_string(new.join("x")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(old.join("x")).unwrap(), "old");
    }

    #[test]
    fn no_old_dir_is_a_no_op() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        assert_eq!(migrate_data_dir(&old, &new).unwrap(), DirMigration::Nothing);
        assert!(!new.exists());
    }

    #[test]
    fn renames_db_with_wal_and_shm() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for f in ["herness.db", "herness.db-wal", "herness.db-shm"] {
            touch(&d.join(f), f);
        }
        assert!(migrate_db_file(d).unwrap());
        for (from, to) in [
            ("herness.db", "harness.db"),
            ("herness.db-wal", "harness.db-wal"),
            ("herness.db-shm", "harness.db-shm"),
        ] {
            assert!(!d.join(from).exists());
            assert_eq!(std::fs::read_to_string(d.join(to)).unwrap(), from);
        }
        assert!(!migrate_db_file(d).unwrap());
    }

    #[test]
    fn db_rename_finishes_after_interruption_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        // Interrupted after the WAL moved.
        touch(&d.join("herness.db"), "db");
        touch(&d.join("harness.db-wal"), "wal");
        assert!(migrate_db_file(d).unwrap());
        assert_eq!(std::fs::read_to_string(d.join("harness.db")).unwrap(), "db");
        assert_eq!(
            std::fs::read_to_string(d.join("harness.db-wal")).unwrap(),
            "wal"
        );
        // Both present: the new one is kept untouched.
        touch(&d.join("herness.db"), "stale");
        assert!(!migrate_db_file(d).unwrap());
        assert_eq!(std::fs::read_to_string(d.join("harness.db")).unwrap(), "db");
    }

    #[test]
    fn rewrites_paths_under_the_old_dir_and_repairs_worktrees() {
        use crate::projects::tests::{core_with, temp_repo, test_project};
        use crate::worker::git;

        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        let repo = temp_repo();
        let llm = std::sync::Arc::new(router::ScriptedLlm::new([]));
        let core = core_with(llm, &new);
        let p = test_project(&core, repo.path());
        let wt_old = old.join("worktrees/1/1");
        std::fs::create_dir_all(wt_old.parent().unwrap()).unwrap();
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-b",
                "harness/issue-1",
                &wt_old.to_string_lossy(),
                "main",
            ],
        )
        .unwrap();
        // Move without the symlink, so only the repair can make git find it again.
        std::fs::rename(&old, &new).unwrap();
        core.db
            .with(|c| {
                c.execute(
                    "INSERT INTO issues (project_id, title, worktree, created_at) VALUES (?1, 't', ?2, 0)",
                    (p.id, wt_old.to_string_lossy()),
                )?;
                c.execute(
                    "INSERT INTO projects (name, path, created_at) VALUES ('inside', ?1, 0)",
                    [old.join("repo").to_string_lossy()],
                )?;
                Ok(())
            })
            .unwrap();

        rewrite_data_dir_paths(&core, &old).unwrap();

        let wt_new = new.join("worktrees/1/1");
        let (wt, inside): (String, String) = core
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT worktree FROM issues), (SELECT path FROM projects WHERE name = 'inside')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(wt, wt_new.to_string_lossy());
        assert_eq!(inside, new.join("repo").to_string_lossy());
        assert_eq!(
            git(&wt_new, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap(),
            "harness/issue-1"
        );
        let list = git(repo.path(), &["worktree", "list", "--porcelain"]).unwrap();
        assert!(list.contains(&*wt_new.to_string_lossy()), "{list}");
        // The test repo's own path is not under the old dir and stays put.
        assert_eq!(
            crate::projects::get(&core, p.id).unwrap().path,
            repo.path().to_string_lossy()
        );
    }
}
