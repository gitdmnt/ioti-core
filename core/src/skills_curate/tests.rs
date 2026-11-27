use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::*;
use crate::skills::{SKILL_FILE, Target};

const DAY: i64 = 24 * 60 * 60 * 1000;
/// 2020-01-10 12:00 UTC (well before the test runs, so a restore's clock is after all activity); activity is put at noon so no time zone moves it to another day.
const BASE: i64 = 1_578_657_600_000;

struct Env {
    tmp: tempfile::TempDir,
    core: Arc<Core>,
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let core = Core::open_in_memory(
        data,
        Arc::new(ioti_router::ScriptedLlm::new([])),
        Arc::new(ioti_router::Catalog::from_models(vec![])),
    )
    .unwrap();
    let external = tmp.path().join("claude-skills");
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
                first_at: Some(BASE),
                last_at: Some(BASE),
                last: None,
            },
        )
        .unwrap();
    Env { tmp, core }
}

impl Env {
    fn bot(&self, name: &str) -> i64 {
        crate::bots::create(
            &self.core,
            &crate::bots::BotInput {
                name: name.into(),
                model: "test/m".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id
    }

    /// A skill made at `BASE`.
    fn skill(&self, target: Target, name: &str) -> Skill {
        let s = skills::create(
            &self.core,
            target,
            skills::Actor::User,
            name,
            "Use it",
            "Body",
            None,
        )
        .unwrap();
        self.set(s.id, "created_at", BASE);
        self.get(s.id)
    }

    fn external(&self, name: &str) -> Skill {
        let d = self.tmp.path().join("claude-skills").join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join(SKILL_FILE),
            format!("---\nname: {name}\ndescription: Outside\n---\nBody\n"),
        )
        .unwrap();
        skills::sync(&self.core).unwrap();
        let s = self
            .core
            .db
            .with(|c| skills::list(c))
            .unwrap()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap();
        self.set(s.id, "created_at", BASE);
        self.get(s.id)
    }

    fn set(&self, id: i64, column: &str, value: i64) {
        self.core
            .db
            .with(|c| {
                Ok(c.execute(
                    &format!("UPDATE skills SET {column} = ?2 WHERE id = ?1"),
                    [id, value],
                )?)
            })
            .unwrap();
    }

    fn get(&self, id: i64) -> Skill {
        self.core.db.with(|c| skills::get(c, id)).unwrap().unwrap()
    }

    /// A task of `bot` that made one request on each of `days` (days after `BASE`).
    fn tasks_on(&self, bot: i64, days: std::ops::RangeInclusive<i64>) {
        self.core
            .db
            .with(|c| {
                c.execute(
                    "INSERT INTO threads(bot_id, created_at) VALUES (?1, 0)",
                    [bot],
                )?;
                let thread = c.last_insert_rowid();
                c.execute(
                    "INSERT INTO tasks(bot_id, thread_id, title, model, created_at, updated_at)
                     VALUES (?1, ?2, 't', 'test/m', 0, 0)",
                    [bot, thread],
                )?;
                for d in days {
                    c.execute(
                        "INSERT INTO requests(ts, thread_id, thread_kind, scope_kind, scope_id, provider, model, api, stop_reason,
                           duration_ms, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input,
                           cost_output, cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                         VALUES (?1, ?2, 'task', 'bot', ?3, 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1)",
                        [BASE + d * DAY, thread, bot],
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }

    fn actions(&self, id: i64) -> Vec<String> {
        skills::events(&self.core, id)
            .unwrap()
            .into_iter()
            .map(|e| e.action)
            .collect()
    }
}

fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

#[test]
fn days_with_tasks_mark_stale_at_20_and_put_away_at_40() {
    let e = env();
    let bot = e.bot("A");
    let s = e.skill(Target::Shared, "g");
    let origin = s.dir.clone();
    e.tasks_on(bot, 1..=19);
    let r = run_at(&e.core, BASE + 30 * DAY, false).unwrap();
    assert!(r.changes.is_empty(), "19 days with tasks: {r:?}");

    // Days without a task do not count: 20 days with tasks, spread over 60 calendar days.
    e.tasks_on(bot, 50..=50);
    let r = run_at(&e.core, BASE + 60 * DAY, false).unwrap();
    assert_eq!(r.changes.len(), 1);
    assert_eq!(
        (r.changes[0].action.as_str(), r.changes[0].days),
        ("stale", 20)
    );
    assert_eq!(e.get(s.id).state, "stale");
    assert_eq!(e.actions(s.id)[0], "stale");
    let again = run_at(&e.core, BASE + 61 * DAY, false).unwrap();
    assert!(again.changes.is_empty(), "stale is noted once");

    e.tasks_on(bot, 61..=80);
    let r = run_at(&e.core, BASE + 90 * DAY, false).unwrap();
    assert_eq!(r.changes[0].action, "archived");
    assert_eq!(r.changes[0].reason.as_deref(), Some("unused"));
    let a = e.get(s.id);
    assert_eq!(a.state, "archived");
    assert_eq!(a.origin_dir.as_deref(), Some(origin.as_str()));
    let stash = e
        .core
        .data_dir
        .join("skills-stash")
        .join(s.id.to_string())
        .join("g");
    assert_eq!(a.dir, stash.to_string_lossy());
    assert!(stash.join(SKILL_FILE).is_file() && !exists(&origin));
    assert!(
        skills::find(&e.core, skills::View::default(), "g").is_err(),
        "a put-away skill is out of the list"
    );
    let status = status(&e.core).unwrap();
    assert_eq!(status.last_at, Some(BASE + 90 * DAY));
    assert_eq!(status.last.unwrap().changes.len(), 1);

    // Undoing the history line puts it back; the clock starts again.
    let line = skills::events(&e.core, s.id).unwrap().remove(0);
    assert!(line.action == "archived" && line.revertable);
    skills::revert(&e.core, line.id, false).unwrap();
    let back = e.get(s.id);
    assert_eq!(
        (back.state.as_str(), back.dir.as_str()),
        ("active", origin.as_str())
    );
    assert!(back.origin_dir.is_none() && exists(&origin));
    assert!(
        !stash.parent().unwrap().exists(),
        "the empty stash folder goes"
    );
    assert!(skills::find(&e.core, skills::View::default(), "g").is_ok());
    let days = idle_days(&e.core).unwrap();
    assert_eq!(days[&s.id], 0);
}

#[test]
fn a_bot_skill_counts_only_that_bots_tasks_and_a_read_resets_the_clock() {
    let e = env();
    let (a, b) = (e.bot("A"), e.bot("B"));
    let s = e.skill(Target::Bot(a), "mine");
    e.tasks_on(b, 1..=45);
    assert!(
        run_at(&e.core, BASE + 50 * DAY, false)
            .unwrap()
            .changes
            .is_empty()
    );
    e.tasks_on(a, 1..=25);
    e.set(s.id, "last_read_at", BASE + 10 * DAY);
    let days = idle_days(&e.core).unwrap();
    assert_eq!(days[&s.id], 15, "days after the day of the last read");
}

#[test]
fn external_locked_pinned_and_disabled_skills_are_never_moved() {
    let e = env();
    let bot = e.bot("A");
    let ext = e.external("outside");
    let locked = e.skill(Target::Shared, "locked");
    e.set(locked.id, "locked", 1);
    let pinned = e.skill(Target::Shared, "pinned");
    e.set(pinned.id, "pinned", 1);
    let off = e.skill(Target::Shared, "off");
    e.set(off.id, "disabled", 1);
    e.tasks_on(bot, 1..=60);
    let r = run_at(&e.core, BASE + 70 * DAY, false).unwrap();
    let mut stale: Vec<&str> = r
        .changes
        .iter()
        .inspect(|c| assert_eq!(c.action, "stale"))
        .map(|c| c.name.as_str())
        .collect();
    stale.sort_unstable();
    assert_eq!(
        stale,
        ["locked", "off", "outside"],
        "pinned is not even marked"
    );
    for s in [&ext, &locked, &pinned, &off] {
        assert!(exists(&s.dir), "{} stays", s.name);
    }
    assert!(
        skills::events(&e.core, ext.id).unwrap()[0]
            .summary
            .contains("not put away")
    );
}

#[test]
fn a_dry_run_changes_nothing_and_the_first_idle_pass_only_starts_the_clock() {
    let e = env();
    let bot = e.bot("A");
    let s = e.skill(Target::Shared, "g");
    e.tasks_on(bot, 1..=45);
    let r = run_at(&e.core, BASE + 50 * DAY, true).unwrap();
    assert!(r.dry_run);
    assert_eq!(r.changes[0].action, "archived");
    assert!(exists(&s.dir) && e.get(s.id).state == "active");
    assert_eq!(
        status(&e.core).unwrap().last_at,
        Some(BASE),
        "a dry run is not a pass"
    );

    e.core
        .db
        .set_setting(STATUS_KEY, &Status::default())
        .unwrap();
    assert!(due(&e.core, BASE + 50 * DAY).unwrap());
    assert!(idle_pass(&e.core, BASE + 50 * DAY).unwrap().is_none());
    assert!(!due(&e.core, BASE + 51 * DAY).unwrap());
    assert!(due(&e.core, BASE + 57 * DAY).unwrap());
    let r = idle_pass(&e.core, BASE + 57 * DAY).unwrap().unwrap();
    assert!(
        r.changes.is_empty(),
        "days before the first look do not count"
    );
}

#[test]
fn restoring_refuses_when_the_place_is_taken_and_a_pass_restores_at_once() {
    let e = env();
    let bot = e.bot("A");
    let a = e.skill(Target::Shared, "a");
    let b = e.skill(Target::Bot(bot), "b");
    e.core.db.set_setting(STALE_DAYS_KEY, &3).unwrap();
    e.core.db.set_setting(ARCHIVE_DAYS_KEY, &5).unwrap();
    e.tasks_on(bot, 1..=5);
    let r = run_at(&e.core, BASE + 10 * DAY, false).unwrap();
    assert_eq!(r.changes.len(), 2, "{r:?}");
    assert!(r.changes.iter().all(|c| c.action == "archived"));

    // The user made `a` again where it was.
    skills::create(
        &e.core,
        Target::Shared,
        skills::Actor::User,
        "a",
        "Again",
        "Body",
        None,
    )
    .unwrap();
    let err = restore(&e.core, a.id).unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");

    let failed = restore_group(&e.core, &r.group_id).unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "a");
    assert_eq!(e.get(b.id).state, "active");
    assert!(PathBuf::from(&b.dir).join(SKILL_FILE).is_file());
    assert_eq!(e.get(a.id).state, "archived", "still kept in the stash");
}
