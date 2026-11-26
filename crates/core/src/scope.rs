//! OWNER: TaskCore. What a task may change: the `scope` of `task_create`, kept in `tasks.scope` and checked
//! against the task's branch before the integration (`worktree::integrate`).
//!
//! A file the branch adds or changes must match one of `paths`; a file it deletes must match one of
//! `may_delete` (a deletion inside `paths` is still out of scope). With the setting [`CHECK_KEY`] on, anything
//! else holds the merge and goes to the user as a report card (`reports::hold_for_scope`); their 「取り込む」
//! widens the scope by exactly those files (`widen`), so the next integration passes. Off (the default), the
//! branch is merged anyway and the handover to the bot lists those files.

use globset::{GlobBuilder, GlobMatcher};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::Core;

/// Setting (bool, default off): changes outside a task's scope hold the merge until the user decides.
pub const CHECK_KEY: &str = "scope_check";

/// Whether [`CHECK_KEY`] is on.
pub fn checked(core: &Core) -> bool {
    core.db
        .setting::<bool>(CHECK_KEY)
        .ok()
        .flatten()
        .unwrap_or(false)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Scope {
    /// Globs of the files the task may add or change, relative to the repository root.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Globs of the files the task may delete.
    #[serde(default)]
    pub may_delete: Vec<String>,
    /// What must stay as it is (for the sub-agent; not checked).
    #[serde(default)]
    pub invariants: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Added,
    Modified,
    Deleted,
}

/// One file a branch changes, relative to the repository root.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Change {
    pub kind: Kind,
    pub path: String,
}

/// `*` and `?` stay inside one path segment, `**` crosses them; `dir/` means `dir/**`.
fn matcher(glob: &str) -> anyhow::Result<GlobMatcher> {
    let g = glob.trim();
    let g = g.strip_prefix("./").unwrap_or(g);
    anyhow::ensure!(!g.is_empty(), "a scope glob is empty");
    anyhow::ensure!(
        !g.starts_with('/') && !g.split('/').any(|s| s == ".."),
        "scope glob `{g}` must be relative to the repository root (no leading `/`, no `..`)"
    );
    let g = if g.ends_with('/') {
        format!("{g}**")
    } else {
        g.to_owned()
    };
    Ok(GlobBuilder::new(&g)
        .literal_separator(true)
        .build()
        .map_err(|e| anyhow::anyhow!("scope glob `{g}` is not a valid glob: {e}"))?
        .compile_matcher())
}

fn matchers(globs: &[String]) -> anyhow::Result<Vec<GlobMatcher>> {
    globs.iter().map(|g| matcher(g)).collect()
}

impl Scope {
    /// Err: a glob that cannot be used.
    pub fn validate(&self) -> anyhow::Result<()> {
        matchers(&self.paths)?;
        matchers(&self.may_delete)?;
        Ok(())
    }

    /// The changes this scope does not allow, in the order given.
    pub fn outside(&self, changes: &[Change]) -> anyhow::Result<Vec<Change>> {
        let (paths, may_delete) = (matchers(&self.paths)?, matchers(&self.may_delete)?);
        Ok(changes
            .iter()
            .filter(|c| {
                let allowed = match c.kind {
                    Kind::Deleted => &may_delete,
                    Kind::Added | Kind::Modified => &paths,
                };
                !allowed.iter().any(|m| m.is_match(&c.path))
            })
            .cloned()
            .collect())
    }

    /// Allows exactly these changes too (the user accepted them).
    pub fn widen(&mut self, changes: &[Change]) {
        for c in changes {
            let list = match c.kind {
                Kind::Deleted => &mut self.may_delete,
                Kind::Added | Kind::Modified => &mut self.paths,
            };
            let glob = globset::escape(&c.path);
            if !list.contains(&glob) {
                list.push(glob);
            }
        }
    }
}

/// `git diff --name-status --no-renames` output as changes (a rename is a deletion and an addition).
pub fn parse_name_status(out: &str) -> Vec<Change> {
    out.lines()
        .filter_map(|l| {
            let (status, path) = l.split_once('\t')?;
            let kind = match status.chars().next()? {
                'A' => Kind::Added,
                'D' => Kind::Deleted,
                _ => Kind::Modified,
            };
            Some(Change {
                kind,
                path: path.to_owned(),
            })
        })
        .collect()
}

/// The task's scope; None = a task from before scopes or without a worktree, which is not checked.
pub fn of_task(core: &Core, task_id: i64) -> anyhow::Result<Option<Scope>> {
    let json: Option<String> = core.db.with(|c| {
        Ok(
            c.query_row("SELECT scope FROM tasks WHERE id = ?1", [task_id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten(),
        )
    })?;
    Ok(match json {
        Some(j) => Some(serde_json::from_str(&j)?),
        None => None,
    })
}

/// The user accepted `changes` of the task's branch: its scope allows them from now on.
pub fn widen_task(core: &Core, task_id: i64, changes: &[Change]) -> anyhow::Result<()> {
    let Some(mut scope) = of_task(core, task_id)? else {
        return Ok(());
    };
    scope.widen(changes);
    core.db.with(|c| {
        c.execute(
            "UPDATE tasks SET scope = ?2 WHERE id = ?1",
            params![task_id, serde_json::to_string(&scope)?],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(kind: Kind, path: &str) -> Change {
        Change {
            kind,
            path: path.into(),
        }
    }

    #[test]
    fn a_change_must_match_paths_and_a_deletion_may_delete() {
        let mut scope = Scope {
            paths: vec!["src/views/*.tsx".into(), "crates/core/".into()],
            may_delete: vec!["src/old/**".into()],
            invariants: String::new(),
        };
        scope.validate().unwrap();
        let changes = [
            change(Kind::Modified, "src/views/TaskView.tsx"),
            change(Kind::Added, "crates/core/src/scope.rs"),
            change(Kind::Deleted, "src/old/a/b.ts"),
            // `*` does not cross a directory.
            change(Kind::Modified, "src/views/deep/X.tsx"),
            change(Kind::Added, "README.md"),
            // In `paths`, yet not in `may_delete`.
            change(Kind::Deleted, "src/views/Queue.tsx"),
        ];
        let outside = scope.outside(&changes).unwrap();
        assert_eq!(outside, changes[3..]);

        scope.widen(&outside);
        assert_eq!(scope.outside(&changes).unwrap(), []);
        // Widened by the files themselves, not by their directories.
        let other = [change(Kind::Deleted, "src/views/Other.tsx")];
        assert_eq!(scope.outside(&other).unwrap(), other);
    }

    #[test]
    fn a_glob_outside_the_repository_is_refused() {
        for bad in ["", "/abs/x", "../x", "a/[b"] {
            let scope = Scope {
                paths: vec![bad.into()],
                ..Default::default()
            };
            assert!(scope.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn name_status_lines_become_changes() {
        assert_eq!(
            parse_name_status("M\ta.txt\nA\tdir/b c.txt\nD\told.txt\nT\tlink\n"),
            [
                change(Kind::Modified, "a.txt"),
                change(Kind::Added, "dir/b c.txt"),
                change(Kind::Deleted, "old.txt"),
                change(Kind::Modified, "link"),
            ]
        );
    }
}
