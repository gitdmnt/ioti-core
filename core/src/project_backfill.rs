//! OWNER: CoreProjects. Infers the project of tasks recorded without one: tasks that ran in the bot
//! workspace before every task had a project. Evidence comes from the task thread's events: project
//! paths named in the user's messages and in tool call arguments, and commit hashes in tool calls and
//! results that resolve in a project's repository. A task is attributed only when all its evidence
//! points to one project. `apply` rewrites `tasks.project_id` and the scope of the requests of the task's thread
//! (`requests.scope_kind`); the result holds counts and ids only, never message text.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rusqlite::params;
use serde::Serialize;
use serde_json::Value;

use crate::Core;

/// What was found for one task without a project.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TaskGuess {
    pub task_id: i64,
    pub title: String,
    /// The inferred project; `None` when there is no evidence or it points to several projects.
    pub project_id: Option<i64>,
    /// `path` | `commit` | `path+commit` (what attributed it) | `none` | `ambiguous`.
    pub reason: String,
    /// Project id -> mentions of its path (user messages and tool call arguments).
    pub paths: BTreeMap<i64, usize>,
    /// Project id -> distinct commit hashes of its repository seen in tool calls and results.
    pub commits: BTreeMap<i64, usize>,
    /// Requests on the task's thread without a project (what `apply` would rewrite).
    pub requests: i64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Plan {
    pub tasks: Vec<TaskGuess>,
    pub applied: bool,
    /// Rows written by `apply` (0 for a dry run).
    pub tasks_rewritten: usize,
    pub requests_rewritten: usize,
}

struct Proj {
    id: i64,
    /// The path and, under the home directory, its `~/` form.
    forms: Vec<String>,
    path: String,
}

/// Infers a project for every task with `project_id` NULL. With `apply` false nothing is written.
pub fn infer_task_projects(core: &Core, apply: bool) -> anyhow::Result<Plan> {
    let home = std::env::var("HOME").unwrap_or_default();
    let projects: Vec<Proj> = core
        .db
        .with(|c| {
            let mut st = c.prepare("SELECT id, path FROM projects ORDER BY id")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?
        .into_iter()
        .map(|(id, path)| {
            let mut forms = vec![path.clone()];
            if let Some(rest) = path
                .strip_prefix(&home)
                .filter(|r| !home.is_empty() && r.starts_with('/'))
            {
                forms.push(format!("~{rest}"));
            }
            Proj { id, forms, path }
        })
        .collect();
    let tasks: Vec<(i64, i64, String, i64)> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT t.id, t.thread_id, t.title,
                    (SELECT COUNT(*) FROM requests r WHERE r.thread_id = t.thread_id AND r.scope_kind IS NOT 'project')
             FROM tasks t WHERE t.project_id IS NULL ORDER BY t.id",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;

    let mut found = Vec::new();
    let mut all_hashes = BTreeSet::new();
    for &(task_id, thread_id, _, _) in &tasks {
        let (paths, hashes) = scan_thread(core, thread_id, &projects)?;
        all_hashes.extend(hashes.iter().cloned());
        found.push((task_id, paths, hashes));
    }
    let commits_of: Vec<(i64, BTreeSet<String>)> = projects
        .iter()
        .map(|p| (p.id, commits_in(Path::new(&p.path), &all_hashes)))
        .collect();

    let mut out = Vec::new();
    for ((task_id, paths, hashes), (_, _, title, requests)) in found.into_iter().zip(&tasks) {
        let commits: BTreeMap<i64, usize> = commits_of
            .iter()
            .map(|(id, set)| (*id, hashes.iter().filter(|h| set.contains(*h)).count()))
            .filter(|(_, n)| *n > 0)
            .collect();
        let candidates: BTreeSet<i64> = paths.keys().chain(commits.keys()).copied().collect();
        let (project_id, reason) = match candidates.len() {
            0 => (None, "none".to_string()),
            1 => {
                let id = *candidates.first().unwrap();
                let by = match (paths.contains_key(&id), commits.contains_key(&id)) {
                    (true, true) => "path+commit",
                    (true, false) => "path",
                    _ => "commit",
                };
                (Some(id), by.to_string())
            }
            _ => (None, "ambiguous".to_string()),
        };
        out.push(TaskGuess {
            task_id,
            title: title.clone(),
            project_id,
            reason,
            paths,
            commits,
            requests: *requests,
        });
    }

    let (mut tasks_rewritten, mut requests_rewritten) = (0, 0);
    if apply {
        core.db.with(|c| {
            let tx = c.transaction()?;
            for g in &out {
                let Some(pid) = g.project_id else { continue };
                tasks_rewritten += tx.execute(
                    "UPDATE tasks SET project_id = ?1 WHERE id = ?2 AND project_id IS NULL",
                    params![pid, g.task_id],
                )?;
                requests_rewritten += tx.execute(
                    "UPDATE requests SET scope_kind = 'project', scope_id = ?1
                     WHERE thread_id = (SELECT thread_id FROM tasks WHERE id = ?2) AND scope_kind IS NOT 'project'",
                    params![pid, g.task_id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })?;
    }
    Ok(Plan {
        tasks: out,
        applied: apply,
        tasks_rewritten,
        requests_rewritten,
    })
}

/// Settings key marking the one-time backfill as done; its value is a [`Done`] record (counts and
/// ids only). Internal state, not editable from the UI.
pub const DONE_KEY: &str = "project_backfill_v1";

/// What the one-time backfill wrote, kept under [`DONE_KEY`].
#[derive(Clone, Debug, Serialize, serde::Deserialize, PartialEq)]
pub struct Done {
    /// Unix milliseconds of the run.
    pub at: i64,
    pub tasks_rewritten: usize,
    pub requests_rewritten: usize,
    /// Project id -> tasks attributed to it.
    pub by_project: BTreeMap<i64, usize>,
    /// Tasks left without a project (no evidence or ambiguous).
    pub unattributed: Vec<i64>,
}

/// Applies [`infer_task_projects`] once per database, at app start. Skipped when [`DONE_KEY`] is
/// set; on an error the key stays unset, so the next start tries again.
pub fn run_once(core: &Core) -> anyhow::Result<Option<Done>> {
    if core.db.setting::<Value>(DONE_KEY)?.is_some() {
        return Ok(None);
    }
    let plan = infer_task_projects(core, true)?;
    let mut by_project = BTreeMap::new();
    let mut unattributed = Vec::new();
    for g in &plan.tasks {
        match g.project_id {
            Some(id) => *by_project.entry(id).or_default() += 1,
            None => unattributed.push(g.task_id),
        }
    }
    let done = Done {
        at: crate::now_ms(),
        tasks_rewritten: plan.tasks_rewritten,
        requests_rewritten: plan.requests_rewritten,
        by_project,
        unattributed,
    };
    core.db.set_setting(DONE_KEY, &done)?;
    Ok(Some(done))
}

/// Path mentions per project and the commit-like words of one thread.
fn scan_thread(
    core: &Core,
    thread_id: i64,
    projects: &[Proj],
) -> anyhow::Result<(BTreeMap<i64, usize>, BTreeSet<String>)> {
    let bodies: Vec<String> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT body FROM events WHERE thread_id = ?1 AND kind = 'message' ORDER BY id",
        )?;
        let rows = st.query_map([thread_id], |r| r.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    let mut paths = BTreeMap::new();
    let mut hashes = BTreeSet::new();
    for body in bodies {
        let Ok(m) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        let blocks = m["content"].as_array().cloned().unwrap_or_default();
        let text_of = |b: &Value| b["text"].as_str().map(str::to_owned);
        let (for_paths, for_hashes): (Vec<String>, Vec<String>) = match m["role"].as_str() {
            Some("user") => (blocks.iter().filter_map(text_of).collect(), vec![]),
            Some("assistant") => {
                let args: Vec<String> = blocks
                    .iter()
                    .filter(|b| b["type"] == "tool_call")
                    .map(|b| b["arguments"].to_string())
                    .collect();
                (args.clone(), args)
            }
            Some("tool_result") => (vec![], blocks.iter().filter_map(text_of).collect()),
            _ => continue,
        };
        for text in &for_paths {
            for p in projects {
                let n: usize = p.forms.iter().map(|f| mentions(text, f)).sum();
                if n > 0 {
                    *paths.entry(p.id).or_insert(0) += n;
                }
            }
        }
        for text in &for_hashes {
            hashes.extend(hex_words(text));
        }
    }
    Ok((paths, hashes))
}

/// Mentions of `path` in `text` that end the path or continue it with `/` (so `/a/b` does not match
/// `/a/bc` or `/a/b-c`, but does match `/a/b/x` and `/a/b.` at the end of a sentence).
fn mentions(text: &str, path: &str) -> usize {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    text.match_indices(path)
        .filter(|(i, _)| {
            let mut rest = text[i + path.len()..].chars();
            match rest.next() {
                None => true,
                Some('.') => !rest.next().is_some_and(word),
                Some(c) => !word(c),
            }
        })
        .count()
}

/// Words of 7 to 40 lowercase hex digits with at least one letter: abbreviated or full commit hashes.
fn hex_words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| {
            (7..=40).contains(&w.len())
                && w.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && w.bytes().any(|b| b.is_ascii_lowercase())
        })
        .map(str::to_owned)
}

/// The words of `words` that name a commit in the repository at `repo` (none if it is not one).
fn commits_in(repo: &Path, words: &BTreeSet<String>) -> BTreeSet<String> {
    if words.is_empty() || !repo.is_dir() {
        return BTreeSet::new();
    }
    let run = || -> anyhow::Result<BTreeSet<String>> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["cat-file", "--batch-check=%(objecttype)"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input: String = words.iter().map(|w| format!("{w}\n")).collect();
        let mut stdin = child.stdin.take().expect("piped stdin");
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let out = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("writer panicked"))??;
        anyhow::ensure!(out.status.success(), "git cat-file failed");
        // One line per input word: the type, or `<word> missing` / `<word> ambiguous`.
        let lines = String::from_utf8_lossy(&out.stdout);
        Ok(words
            .iter()
            .zip(lines.lines())
            .filter(|(_, l)| *l == "commit")
            .map(|(w, _)| w.clone())
            .collect())
    };
    run().unwrap_or_else(|e| {
        tracing::warn!("commit lookup in {}: {e:#}", repo.display());
        BTreeSet::new()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn mention_boundaries() {
        assert_eq!(mentions("cd /a/b && ls /a/b/x", "/a/b"), 2);
        assert_eq!(mentions("Repo: /a/b. Read it", "/a/b"), 1);
        assert_eq!(mentions("/a/bc /a/b-c /a/b.bak", "/a/b"), 0);
        let words: Vec<String> =
            hex_words("[main 1a2b3c4] fix 1795601593851 deadbee abcdefg").collect();
        assert_eq!(words, ["1a2b3c4", "deadbee"]);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn infers_from_paths_and_commits_and_applies() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("alpha"), tmp.path().join("beta"));
        // Different messages, so the two repositories do not share an identical commit.
        for (d, msg) in [(&a, "alpha"), (&b, "beta")] {
            std::fs::create_dir_all(d).unwrap();
            git(d, &["init", "-q"]);
            let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
            git(
                d,
                &[&id[..], &["commit", "-q", "--allow-empty", "-m", msg]].concat(),
            );
        }
        let sha_b = git(&b, &["rev-parse", "HEAD"]);
        let core = Core::open_in_memory(
            tmp.path().join("data"),
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap();
        let (pa, pb) = (a.display().to_string(), b.display().to_string());
        let user = |text: &str| {
            serde_json::json!({"role": "user", "content": [{"type": "text", "text": text}]})
                .to_string()
        };
        let call = |cmd: &str| {
            serde_json::json!({"role": "assistant", "content": [{"type": "tool_call", "id": "1", "name": "bash", "arguments": {"command": cmd}}]}).to_string()
        };
        let result = |text: &str| {
            serde_json::json!({"role": "tool_result", "content": [{"type": "text", "text": text}]})
                .to_string()
        };
        let events = [
            (11, user(&format!("Repo: {pa}. Fix it."))),
            (11, call(&format!("cd {pa} && cargo test"))),
            (12, call("git log --oneline -3")),
            (12, result(&format!("{sha_b} x"))),
            (13, call(&format!("ls {pa} {pb}"))),
            (14, user("Look around.")),
        ];
        core.db
            .with(|c| {
                c.execute_batch(&format!(
                    "INSERT INTO bots(id, name, model, created_at) VALUES (1, 'b', 'p/m', 0);
                     INSERT INTO projects(id, name, path, default_branch, created_at) VALUES (1, 'alpha', '{pa}', 'main', 0), (2, 'beta', '{pb}', 'main', 0);
                     INSERT INTO threads(id, bot_id, created_at) VALUES (11, 1, 0), (12, 1, 0), (13, 1, 0), (14, 1, 0);
                     INSERT INTO tasks(id, bot_id, thread_id, title, model, status, created_at, updated_at) VALUES
                       (1, 1, 11, 'one', 'p/m', 'done', 0, 0), (2, 1, 12, 'two', 'p/m', 'done', 0, 0),
                       (3, 1, 13, 'three', 'p/m', 'done', 0, 0), (4, 1, 14, 'four', 'p/m', 'done', 0, 0);
                     INSERT INTO requests (ts, thread_id, thread_kind, provider, model, api, stop_reason, duration_ms, input_tokens,
                       output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output, cost_cache_read,
                       cost_cache_write, cost_total, cost_no_cache, context_window) VALUES
                       (1, 11, 'task', 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1),
                       (2, 11, 'compaction', 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1),
                       (3, 12, 'task', 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1);"
                ))?;
                for (thread, body) in &events {
                    c.execute(
                        "INSERT INTO events(thread_id, epoch, kind, body, created_at) VALUES (?1, 0, 'message', ?2, 0)",
                        params![thread, body],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let plan = infer_task_projects(&core, false).unwrap();
        let got: Vec<_> = plan
            .tasks
            .iter()
            .map(|g| (g.task_id, g.project_id, g.reason.as_str(), g.requests))
            .collect();
        assert_eq!(
            got,
            [
                (1, Some(1), "path", 2),
                (2, Some(2), "commit", 1),
                (3, None, "ambiguous", 0),
                (4, None, "none", 0),
            ]
        );
        assert_eq!((plan.tasks_rewritten, plan.requests_rewritten), (0, 0));
        let nulls = |core: &Core| {
            core.db
                .with(|c| {
                    Ok(c.query_row(
                        "SELECT COUNT(*) FROM requests WHERE scope_kind IS NOT 'project'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )?)
                })
                .unwrap()
        };
        assert_eq!(nulls(&core), 3);

        let done = run_once(&core).unwrap().unwrap();
        assert_eq!((done.tasks_rewritten, done.requests_rewritten), (2, 3));
        assert_eq!(done.by_project, BTreeMap::from([(1, 1), (2, 1)]));
        assert_eq!(done.unattributed, [3, 4]);
        assert_eq!(nulls(&core), 0);
        let left = infer_task_projects(&core, false).unwrap();
        assert_eq!(left.tasks.len(), 2);
        // Marked done: a second start does nothing.
        assert_eq!(run_once(&core).unwrap(), None);
        assert_eq!(core.db.setting::<Done>(DONE_KEY).unwrap(), Some(done));
    }

    /// Dry run on a copy of a real database: `HARNESS_BACKFILL_DIR=<dir with harness.db> cargo test -p
    /// ioti-core --lib backfill_dry_run -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn backfill_dry_run() {
        let Ok(dir) = std::env::var("HARNESS_BACKFILL_DIR") else {
            return;
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let core = Core::open(
            dir.into(),
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
            Arc::new(ioti_router::AuthStore::in_memory()),
            rt.handle().clone(),
            &[&crate::agent::testutil::SPEAKERS],
        )
        .unwrap();
        let plan = infer_task_projects(&core, false).unwrap();
        for g in &plan.tasks {
            println!(
                "#{} {:?} {} paths {:?} commits {:?} requests {} {}",
                g.task_id, g.project_id, g.reason, g.paths, g.commits, g.requests, g.title
            );
        }
        let mut by: BTreeMap<Option<i64>, (usize, i64)> = BTreeMap::new();
        for g in &plan.tasks {
            let e = by.entry(g.project_id).or_default();
            e.0 += 1;
            e.1 += g.requests;
        }
        println!("{by:?}");
    }
}
