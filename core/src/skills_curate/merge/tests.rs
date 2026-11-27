use std::path::Path;
use std::sync::Arc;

use router::ScriptedLlm;
use serde_json::json;

use super::*;
use crate::agent::testutil;
use crate::skills::{SKILL_FILE, View};
use crate::skills_curate::{Status, restore, run};

struct Env {
    core: Arc<Core>,
    llm: Arc<ScriptedLlm>,
    dir: tempfile::TempDir,
    bot: i64,
}

/// A core whose model answers with `replies` in turn, one bot, and curation past its first look.
fn env(replies: &[serde_json::Value]) -> Env {
    let (core, llm, dir) = testutil::core(
        replies
            .iter()
            .map(|r| ScriptedLlm::text(&r.to_string()))
            .collect(),
        200_000,
    );
    let external = dir.path().join("claude-skills");
    core.db
        .set_setting(
            skills::EXTERNAL_DIRS_KEY,
            &vec![external.to_string_lossy().into_owned()],
        )
        .unwrap();
    core.db
        .set_setting(
            STATUS_KEY,
            &Status {
                first_at: Some(0),
                last_at: Some(0),
                last: None,
            },
        )
        .unwrap();
    let bot = crate::bots::create(
        &core,
        &crate::bots::BotInput {
            name: "Ann".into(),
            model: "test/m".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .id;
    Env {
        core,
        llm,
        dir,
        bot,
    }
}

impl Env {
    fn user(&self, target: Target, name: &str, description: &str, body: &str) -> Skill {
        skills::create(
            &self.core,
            target,
            Actor::User,
            name,
            description,
            body,
            None,
        )
        .unwrap()
    }

    /// A managed skill of the bot.
    fn managed(&self, name: &str, description: &str, body: &str) -> Skill {
        skills::create(
            &self.core,
            Target::Managed(Scope::Bot(self.bot)),
            Actor::Curator { round: 0 },
            name,
            description,
            body,
            None,
        )
        .unwrap()
    }

    fn file(&self, root: &Path, name: &str) -> Skill {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join(SKILL_FILE),
            format!("---\nname: {name}\ndescription: Git by hand\n---\nBody\n"),
        )
        .unwrap();
        skills::sync(&self.core).unwrap();
        let dir = d.to_string_lossy().into_owned();
        self.all().into_iter().find(|s| s.dir == dir).unwrap()
    }

    fn all(&self) -> Vec<Skill> {
        self.core.db.with(|c| skills::list(c)).unwrap()
    }

    fn get(&self, id: i64) -> Skill {
        self.core.db.with(|c| skills::get(c, id)).unwrap().unwrap()
    }

    fn set(&self, id: i64, column: &str, value: &str) {
        self.core
            .db
            .with(|c| {
                Ok(c.execute(
                    &format!("UPDATE skills SET {column} = ?2 WHERE id = ?1"),
                    rusqlite::params![id, value],
                )?)
            })
            .unwrap();
    }

    fn text(&self, s: &Skill) -> String {
        std::fs::read_to_string(Path::new(&self.get(s.id).dir).join(SKILL_FILE)).unwrap()
    }

    fn asked(&self) -> usize {
        self.llm.seen.lock().unwrap().len()
    }

    fn view(&self) -> View {
        View {
            bot: Some(self.bot),
            project: None,
            ..Default::default()
        }
    }

    fn actions(&self, id: i64) -> Vec<String> {
        skills::events(&self.core, id)
            .unwrap()
            .into_iter()
            .map(|e| e.action)
            .collect()
    }
}

fn names(c: &Candidate) -> Vec<&str> {
    c.skills.iter().map(|m| m.name.as_str()).collect()
}

#[tokio::test]
async fn skills_that_are_not_alike_ask_no_model() {
    let e = env(&[]);
    e.managed(
        "deploy-keys",
        "Rotating the keys of the deploy server",
        "Old key last.",
    );
    e.managed(
        "lint-fixes",
        "What the linter wants before a commit",
        "Run it twice.",
    );
    e.user(
        Target::Shared,
        "notes",
        "Writing release notes",
        "One line per change.",
    );
    let r = run(&e.core, false).await.unwrap();
    assert!(r.candidates.is_empty() && r.changes.is_empty() && r.merge_error.is_none());
    assert_eq!(e.asked(), 0);
}

#[tokio::test]
async fn alike_skills_are_merged_with_one_request_and_the_pass_is_undone_at_once() {
    let e = env(&[json!({"merges": [{
        "group": 1, "into": "deploy-keys", "from": ["deploy-rollback"],
        "description": "Deploying: rotating the keys and going back a release",
        "body": "# Deploy\n\n## Keys\nOld key last.\n\n## Rollback\nSee references/rollback.md.",
        "references": [{"file": "references/rollback.md", "content": "Tag first, then the switch."}],
        "why": "both are the deploy runbook"}]})]);
    let keys = e.managed(
        "deploy-keys",
        "Rotating the keys of the deploy server",
        "Old key last.",
    );
    let back = e.managed(
        "deploy-rollback",
        "Going back to the release before",
        "Tag first.",
    );
    e.managed(
        "lint-fixes",
        "What the linter wants before a commit",
        "Run it twice.",
    );
    let before = e.text(&keys);
    for _ in 0..3 {
        skills::record_read(&e.core, &back, Some(e.bot), None, false).unwrap();
    }

    // A dry run shows the pair and asks nothing.
    let dry = run(&e.core, true).await.unwrap();
    assert_eq!(dry.candidates.len(), 1);
    assert_eq!(
        names(&dry.candidates[0]),
        ["deploy-keys", "deploy-rollback"]
    );
    assert_eq!(dry.candidates[0].reasons, ["prefix"]);
    assert_eq!(e.asked(), 0);
    assert_eq!(e.text(&keys), before);

    let r = run(&e.core, false).await.unwrap();
    assert_eq!(e.asked(), 1);
    assert!(r.failed.is_empty() && r.merge_error.is_none(), "{r:?}");
    {
        // Only the candidates went to the model, with their numbers.
        let seen = e.llm.seen.lock().unwrap();
        let prompt = thread::visible_text(&seen[0].messages[0]);
        assert!(prompt.contains("Old key last.") && prompt.contains("Tag first."));
        assert!(prompt.contains("read 3 times") && !prompt.contains("lint-fixes"));
    }
    let acts: Vec<(&str, &str)> = r
        .changes
        .iter()
        .map(|c| (c.name.as_str(), c.action.as_str()))
        .collect();
    assert_eq!(
        acts,
        [("deploy-keys", "rewritten"), ("deploy-rollback", "merged")]
    );
    assert_eq!(r.changes[1].into.as_deref(), Some("deploy-keys"));

    // The skill merged into: written through the write path, naming what it took in.
    let text = e.text(&keys);
    assert!(text.starts_with("---\nname: deploy-keys\ndescription: \"Deploying: rotating"));
    assert!(text.contains("## Rollback") && text.contains("Formerly: `deploy-rollback`."));
    let now = e.get(keys.id);
    assert_eq!(now.read_count, 3);
    assert!(Path::new(&now.dir).join("references/rollback.md").is_file());
    assert_eq!(e.actions(keys.id), ["patched", "patched", "created"]);

    // The merged skill: put away with `merged_into`, and its name leads to the other.
    let gone = e.get(back.id);
    assert_eq!(
        (
            gone.state.as_str(),
            gone.archive_reason.as_deref(),
            gone.merged_into
        ),
        ("archived", Some("merged"), Some(keys.id))
    );
    assert!(gone.dir.contains("skills-managed/.archive/") && Path::new(&gone.dir).is_dir());
    assert!(!Path::new(&back.dir).exists());
    assert_eq!(e.actions(back.id)[0], "merged");
    let read = skills::read(&e.core, e.view(), None, "deploy-rollback", None).unwrap();
    assert!(read.starts_with("# Skill `deploy-keys`") && read.contains("## Rollback"));
    assert!(read.contains("`deploy-rollback` is now `deploy-keys`"));
    assert_eq!(e.get(keys.id).read_count, 4);
    let last = crate::skills_curate::status(&e.core).unwrap().last.unwrap();
    assert_eq!(last.changes, r.changes);

    // A pair the model has seen is not asked about again.
    let again = run(&e.core, false).await.unwrap();
    assert!(again.candidates.is_empty());
    assert_eq!(e.asked(), 1);

    // The whole pass goes back from what was saved before it wrote.
    skills::revert_group(&e.core, &r.group_id, false).unwrap();
    assert_eq!(e.text(&keys), before);
    assert!(!Path::new(&now.dir).join("references/rollback.md").exists());
    let back_now = e.get(back.id);
    assert_eq!(
        (
            back_now.state.as_str(),
            back_now.merged_into,
            back_now.dir.as_str()
        ),
        ("active", None, back.dir.as_str())
    );
    let read = skills::read(&e.core, e.view(), None, "deploy-rollback", None).unwrap();
    assert!(read.starts_with("# Skill `deploy-rollback`") && read.contains("Tag first."));
    assert_eq!(e.get(keys.id).read_count, 1);
}

#[tokio::test]
async fn the_users_skills_of_one_place_go_under_a_new_skill_there() {
    let e = env(&[json!({"merges": [{
        "group": 1, "into": "notes", "from": ["notes-release", "notes-meeting"],
        "description": "Writing notes: releases and meetings",
        "body": "# Notes\n\nOne line per change. Decisions first.", "why": "one craft"}]})]);
    let a = e.user(
        Target::Shared,
        "notes-release",
        "Writing release notes",
        "One line per change.",
    );
    let b = e.user(
        Target::Shared,
        "notes-meeting",
        "Minutes of a meeting",
        "Decisions first.",
    );
    // The same first word in another place (the bot's own skills) is no pair with these.
    let own = e.user(
        Target::Bot(e.bot),
        "notes-private",
        "The bot's diary",
        "Nothing here.",
    );

    let r = run(&e.core, false).await.unwrap();
    assert_eq!(e.asked(), 1);
    assert!(r.failed.is_empty() && r.merge_error.is_none(), "{r:?}");
    assert_eq!(r.candidates.len(), 1);
    assert_eq!(names(&r.candidates[0]), ["notes-meeting", "notes-release"]);
    let made = e.all().into_iter().find(|s| s.name == "notes").unwrap();
    assert_eq!((made.kind, made.scope()), (Kind::Shared, Scope::All));
    assert!(
        e.text(&made)
            .contains("Formerly: `notes-release`, `notes-meeting`.")
    );
    for s in [&a, &b] {
        let gone = e.get(s.id);
        assert_eq!(gone.merged_into, Some(made.id));
        assert!(gone.dir.contains(&format!("skills-stash/{}/", s.id)));
        let read = skills::read(&e.core, e.view(), None, &s.name, None).unwrap();
        assert!(read.starts_with("# Skill `notes`"));
    }
    assert_eq!(e.get(own.id).state, "active");

    // Undoing the pass brings both back and puts the new skill away.
    skills::revert_group(&e.core, &r.group_id, false).unwrap();
    assert_eq!((e.get(a.id).dir, e.get(b.id).dir), (a.dir, b.dir));
    assert_eq!(e.get(made.id).state, "archived");
    let read = skills::read(&e.core, e.view(), None, "notes-meeting", None).unwrap();
    assert!(read.starts_with("# Skill `notes-meeting`"));
}

#[tokio::test]
async fn one_merged_skill_comes_back_by_itself_with_its_name() {
    let e = env(&[json!({"merges": [{
        "group": 1, "into": "deploy-keys", "from": ["deploy-rollback"], "body": "Both, in short."}]})]);
    let keys = e.managed(
        "deploy-keys",
        "Rotating the keys of the deploy server",
        "Old key last.",
    );
    let back = e.managed(
        "deploy-rollback",
        "Going back to the release before",
        "Tag first.",
    );
    // The idle pass, in the bot's slot.
    let r = crate::skills_curate::idle(&e.core, e.bot, now_ms())
        .await
        .unwrap()
        .unwrap();
    assert!(r.merge_error.is_none() && e.asked() == 1);
    assert_eq!(e.get(back.id).merged_into, Some(keys.id));
    let line = skills::events(&e.core, back.id).unwrap().remove(0);
    assert!(line.action == "merged" && line.revertable);

    restore(&e.core, back.id).unwrap();
    let now = e.get(back.id);
    assert_eq!(
        (now.state.as_str(), now.merged_into, now.dir),
        ("active", None, back.dir)
    );
    let read = skills::read(&e.core, e.view(), None, "deploy-rollback", None).unwrap();
    assert!(read.starts_with("# Skill `deploy-rollback`") && read.contains("Tag first."));
    // The skill it was merged into keeps what was written; that is undone from its own history line.
    assert!(e.text(&keys).contains("Both, in short."));
}

#[tokio::test]
async fn external_repository_copied_and_locked_skills_are_in_no_pair() {
    // Every skill here starts with `git-` and has the same description: alike by every number.
    let e = env(&[]);
    let shared = skills::shared_dir(&e.core.data_dir);
    let free = e.file(&shared, "git-free");
    let locked = e.file(&shared, "git-locked");
    skills::set_locked(&e.core, locked.id, true).unwrap();
    let pinned = e.file(&shared, "git-pinned");
    skills::set_pinned(&e.core, pinned.id, true).unwrap();
    let off = e.file(&shared, "git-off");
    skills::set_disabled(&e.core, off.id, true).unwrap();
    let outside = e.file(&e.dir.path().join("claude-skills"), "git-outside");
    assert_eq!(outside.kind, Kind::External);
    let repo = e.dir.path().join("repo");
    e.core
        .db
        .with(|c| {
            Ok(c.execute(
                "INSERT INTO projects(id, name, path, default_branch, created_at) VALUES (1, 'web', ?1, 'main', 0)",
                [repo.to_string_lossy()],
            )?)
        })
        .unwrap();
    let in_repo = e.file(&repo.join(".claude/skills"), "git-repo");
    assert_eq!(in_repo.kind, Kind::Repo);
    // The project's copy of a repository's skill, beside a managed skill of the same project.
    let managed = skills::managed_dir(&e.core.data_dir).join("project-1");
    let copy = e.file(&managed, "git-repo");
    e.set(copy.id, "repo_hash", &in_repo.hash);
    let beside = e.file(&managed, "git-made");
    assert_eq!((copy.kind, beside.kind), (Kind::Managed, Kind::Managed));

    let r = run(&e.core, false).await.unwrap();
    assert!(r.candidates.is_empty() && r.changes.is_empty(), "{r:?}");
    assert_eq!(e.asked(), 0);

    // With a second free skill beside each, only the free ones pair up, each in its place.
    e.file(&shared, "git-also");
    e.file(&managed, "git-more");
    let dry = run(&e.core, true).await.unwrap();
    let pairs: Vec<Vec<&str>> = dry.candidates.iter().map(names).collect();
    assert_eq!(pairs.len(), 2);
    assert!(pairs.contains(&vec!["git-also", "git-free"]));
    assert!(pairs.contains(&vec!["git-made", "git-more"]));
    assert_eq!(free.kind, Kind::Shared);
}

#[tokio::test]
async fn a_plan_that_reaches_outside_its_group_changes_nothing() {
    let e = env(&[json!({"merges": [
        {"group": 1, "into": "deploy-keys", "from": ["lint-fixes"], "body": "All of it."},
        {"group": 1, "into": "git-locked", "from": ["deploy-rollback"], "body": "All of it."},
        {"group": 7, "into": "deploy-keys", "from": ["deploy-rollback"], "body": "All of it."}]})]);
    let keys = e.managed(
        "deploy-keys",
        "Rotating the keys of the deploy server",
        "Old key last.",
    );
    let back = e.managed(
        "deploy-rollback",
        "Going back to the release before",
        "Tag first.",
    );
    let lint = e.managed(
        "lint-fixes",
        "What the linter wants before a commit",
        "Run it twice.",
    );
    let locked = e.user(Target::Shared, "git-locked", "Git by hand", "Mine.");
    skills::set_locked(&e.core, locked.id, true).unwrap();
    let texts: Vec<String> = [&keys, &back, &lint, &locked].map(|s| e.text(s)).into();

    let r = run(&e.core, false).await.unwrap();
    assert_eq!(e.asked(), 1);
    assert_eq!(r.failed.len(), 3, "{r:?}");
    assert!(r.changes.is_empty());
    for (s, was) in [&keys, &back, &lint, &locked].into_iter().zip(&texts) {
        assert_eq!((e.get(s.id).state.as_str(), &e.text(s)), ("active", was));
    }
}

#[tokio::test]
async fn merging_switched_off_looks_for_nothing_and_a_failed_request_leaves_the_pass() {
    let e = env(&[json!("I would rather not say.")]);
    e.managed(
        "deploy-keys",
        "Rotating the keys of the deploy server",
        "Old key last.",
    );
    e.managed(
        "deploy-rollback",
        "Going back to the release before",
        "Tag first.",
    );
    e.core.db.set_setting(ENABLED_KEY, &false).unwrap();
    let r = run(&e.core, false).await.unwrap();
    assert!(r.candidates.is_empty());
    assert_eq!(e.asked(), 0);

    // On again, with a model whose answer is no plan: the pass stands, says why, and asks again next time.
    e.core.db.set_setting(ENABLED_KEY, &true).unwrap();
    let r = run(&e.core, false).await.unwrap();
    assert_eq!(r.candidates.len(), 1);
    assert!(r.merge_error.is_some() && r.changes.is_empty());
    assert_eq!(e.asked(), 1);
    assert_eq!(run(&e.core, true).await.unwrap().candidates.len(), 1);
}

#[tokio::test]
async fn words_shared_reads_and_shared_lines_make_a_pair_and_a_long_managed_skill_is_one_alone() {
    let e = env(&[]);
    // Words of name and description.
    e.managed("rotate-deploy-keys", "Rotating the deploy keys", "A.");
    e.managed("deploy-keys-rotation", "Rotating deploy keys", "B.");
    // Read in the same two threads.
    let x = e.managed("alpha", "Starting the staging database", "C.");
    let y = e.managed("omega", "Sending the weekly letter", "D.");
    for thread in [901, 902] {
        skills::record_read(&e.core, &x, Some(e.bot), Some(thread), false).unwrap();
        skills::record_read(&e.core, &y, Some(e.bot), Some(thread), false).unwrap();
    }
    // Lines of the body.
    let lines = "Check the lock file first.\nRun the build twice.\nNever skip the hooks.\nAsk before a force push.";
    e.managed("builds", "Building the desktop app", lines);
    e.managed(
        "hooks",
        "What the commit hooks expect",
        &format!("{lines}\nOne more of its own."),
    );
    // Too long by itself.
    e.managed(
        "atlas",
        "Where every service lives",
        &"A long line of detail.\n".repeat(800),
    );

    let dry = run(&e.core, true).await.unwrap();
    let found: Vec<(Vec<&str>, Vec<&str>)> = dry
        .candidates
        .iter()
        .map(|c| (names(c), c.reasons.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(found.len(), 4, "{found:?}");
    assert!(found.contains(&(
        vec!["deploy-keys-rotation", "rotate-deploy-keys"],
        vec!["words"]
    )));
    assert!(found.contains(&(vec!["alpha", "omega"], vec!["coread"])));
    assert!(found.contains(&(vec!["builds", "hooks"], vec!["body"])));
    assert!(found.contains(&(vec!["atlas"], vec!["size"])));
    assert_eq!(e.asked(), 0);
}
