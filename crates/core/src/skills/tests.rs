use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::*;

fn write_skill(root: &Path, dir: &str, text: &str) -> PathBuf {
    let d = root.join(dir);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(SKILL_FILE), text).unwrap();
    d
}

fn skill_text(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n# {name}\n\nBody.\n")
}

struct Env {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    home: PathBuf,
    core: Arc<Core>,
}

fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let core = Core::open_in_memory(
        data.clone(),
        Arc::new(router::ScriptedLlm::new([])),
        Arc::new(router::Catalog::from_models(vec![])),
    )
    .unwrap();
    Env {
        _tmp: tmp,
        data,
        home,
        core,
    }
}

impl Env {
    fn sync(&self) -> SyncReport {
        sync_with_home(&self.core, Some(&self.home)).unwrap()
    }

    fn rows(&self) -> Vec<Skill> {
        self.core.db.with(|c| list(c)).unwrap()
    }

    fn row(&self, name: &str, kind: Kind) -> Skill {
        self.rows()
            .into_iter()
            .find(|s| s.name == name && s.kind == kind)
            .unwrap_or_else(|| panic!("no {kind:?} skill {name}"))
    }

    fn lock(&self, id: i64) {
        self.core
            .db
            .with(|c| Ok(c.execute("UPDATE skills SET locked = 1 WHERE id = ?1", [id])?))
            .unwrap();
    }
}

#[test]
fn frontmatter_forms() {
    let (fm, body) = parse_frontmatter(
        "\u{feff}---\r\nname: a-b\r\ndescription: \"Quoted: \\\"x\\\" \\u00e9\" # note\r\n---\r\nBody\r\n",
    )
    .unwrap();
    assert_eq!(fm.name.as_deref(), Some("a-b"));
    assert_eq!(fm.description.as_deref(), Some("Quoted: \"x\" é"));
    assert_eq!(body, "Body\r\n");

    let (fm, _) = parse_frontmatter(
        "---\nname: x\ndescription: >\n  Folded over\n  two lines.\n\n  Second paragraph.\nlicense: MIT\nmetadata:\n  hide: true\n---\n",
    )
    .unwrap();
    assert_eq!(
        fm.description.as_deref(),
        Some("Folded over two lines.\nSecond paragraph.")
    );
    assert!(!fm.hide, "nested keys are not top-level");

    let (fm, _) = parse_frontmatter(
        "---\nname: 'it''s'\ndescription: |-\n  line one\n    indented\nwhen_to_use: plain value\n  continued # comment\ndisable-model-invocation: true\n---\n",
    )
    .unwrap();
    assert_eq!(fm.name.as_deref(), Some("it's"));
    assert_eq!(fm.description.as_deref(), Some("line one\n  indented"));
    assert_eq!(fm.when_to_use.as_deref(), Some("plain value continued"));
    assert!(fm.hide);

    let (fm, _) = parse_frontmatter("---\nhide: yes\n---\n").unwrap();
    assert!(fm.hide);
    assert_eq!(fm.description, None);

    assert!(parse_frontmatter("# no frontmatter\n").is_none());
    assert!(parse_frontmatter("---\nname: x\n").is_none(), "unclosed");
}

#[test]
fn sanitises_descriptions() {
    assert_eq!(
        sanitize_description("Use <system>`this`</system>\n\tnow\u{200b}!\u{7} ~~~fence~~~  "),
        "Use systemthis/system now ! ~fence~"
    );
    assert_eq!(sanitize_description(" \n\u{0}\t"), "");
}

#[test]
fn names() {
    assert!(valid_name("a"));
    assert!(valid_name("tauri-command-add"));
    assert!(valid_name(&"a".repeat(64)));
    assert!(!valid_name(&"a".repeat(65)));
    for bad in ["", "-a", "A", "a_b", "a/b", "..", "a b", "日本"] {
        assert!(!valid_name(bad), "{bad}");
    }
}

#[test]
fn scans_every_location_and_skips_what_is_not_a_skill() {
    let e = env();
    let claude = e.home.join(".claude/skills");
    let agents = e.home.join(".agents/skills");
    write_skill(&claude, "good", &skill_text("good", "Does <good> things"));
    write_skill(&claude, "synced/inner", &skill_text("inner", "synced"));
    write_skill(&claude, "synced", &skill_text("synced", "reserved"));
    write_skill(&claude, ".hidden", &skill_text("hidden", "dot"));
    std::fs::create_dir_all(claude.join("empty")).unwrap();
    write_skill(&claude, "nodesc", "---\nname: nodesc\n---\nBody\n");
    write_skill(&claude, "nofm", "Body only\n");
    write_skill(&claude, "badname", &skill_text("Bad_Name", "x"));
    write_skill(
        &claude,
        "otherdir",
        &skill_text("renamed", "Name differs from dir"),
    );
    write_skill(
        &claude,
        "when",
        "---\nname: when\ndescription: Base.\nwhen_to_use: When asked.\n---\n",
    );
    std::fs::create_dir_all(&agents).unwrap();
    // A symlink to a skill another root already has counts once, for the stronger root.
    std::os::unix::fs::symlink(claude.join("good"), agents.join("good")).unwrap();
    write_skill(
        &agents,
        "agent-only",
        &skill_text("agent-only", "From agents"),
    );

    write_skill(
        &shared_dir(&e.data),
        "shared-one",
        &skill_text("shared-one", "Shared"),
    );
    write_skill(
        &bot_dir(&e.data, 3),
        "bot-one",
        &skill_text("bot-one", "Bot"),
    );
    let managed = managed_dir(&e.data);
    write_skill(&managed.join("bot-3"), "auto", &skill_text("auto", "Auto"));
    write_skill(
        &managed.join("project-7"),
        "mismatch",
        &skill_text("other", "Auto"),
    );
    write_skill(
        &managed.join(".archive/bot-3"),
        "old",
        &skill_text("old", "Archived"),
    );
    let repo = e.data.join("repo");
    write_skill(
        &repo.join(".claude/skills"),
        "repo-one",
        &skill_text("repo-one", "Repo"),
    );

    let external: Vec<String> = EXTERNAL_DIRS_DEFAULT
        .iter()
        .map(|s| s.to_string())
        .collect();
    let found = scan(&roots(
        &e.data,
        Some(&e.home),
        &external,
        &[(7, repo.clone())],
    ));
    let by_dir: BTreeMap<String, &Found> = found
        .iter()
        .map(|f| {
            let rel = f.dir.strip_prefix(e.data.parent().unwrap()).unwrap();
            (rel.to_string_lossy().into_owned(), f)
        })
        .collect();
    assert_eq!(
        by_dir.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "data/bots/3/skills/bot-one",
            "data/repo/.claude/skills/repo-one",
            "data/skills-managed/bot-3/auto",
            "data/skills-managed/project-7/mismatch",
            "data/skills/shared-one",
            "home/.agents/skills/agent-only",
            "home/.claude/skills/badname",
            "home/.claude/skills/good",
            "home/.claude/skills/nodesc",
            "home/.claude/skills/nofm",
            "home/.claude/skills/otherdir",
            "home/.claude/skills/when",
        ]
    );
    let get = |k: &str| by_dir[k];
    let good = get("home/.claude/skills/good");
    assert_eq!(
        (
            good.kind,
            good.scope,
            good.name.as_str(),
            good.description.as_str()
        ),
        (Kind::External, Scope::All, "good", "Does good things")
    );
    assert_eq!(good.problem, None);
    assert_eq!(good.hash.len(), 64);
    assert_eq!(
        get("home/.claude/skills/nodesc").problem.as_deref(),
        Some("no description")
    );
    assert_eq!(
        get("home/.claude/skills/nofm").problem.as_deref(),
        Some("no frontmatter")
    );
    assert!(get("home/.claude/skills/badname").problem.is_some());
    let other = get("home/.claude/skills/otherdir");
    assert_eq!((other.name.as_str(), &other.problem), ("renamed", &None));
    assert!(
        get("data/skills-managed/project-7/mismatch")
            .problem
            .is_some()
    );
    assert_eq!(
        get("home/.claude/skills/when").description,
        "Base. When asked."
    );
    let auto = get("data/skills-managed/bot-3/auto");
    assert_eq!((auto.kind, auto.scope), (Kind::Managed, Scope::Bot(3)));
    let repo_one = get("data/repo/.claude/skills/repo-one");
    assert_eq!(
        (repo_one.kind, repo_one.scope),
        (Kind::Repo, Scope::Project(7))
    );
    assert!(found.windows(2).all(|w| w[0].priority <= w[1].priority));
}

#[test]
fn collisions_follow_the_location_order() {
    let e = env();
    let claude = e.home.join(".claude/skills");
    let agents = e.home.join(".agents/skills");
    write_skill(&shared_dir(&e.data), "x", &skill_text("x", "user x"));
    write_skill(
        &managed_dir(&e.data).join("bot-1"),
        "x",
        &skill_text("x", "managed x"),
    );
    write_skill(
        &managed_dir(&e.data).join("bot-1"),
        "y",
        &skill_text("y", "managed y"),
    );
    write_skill(&claude, "z", &skill_text("z", "claude z"));
    write_skill(&agents, "z", &skill_text("z", "agents z"));
    write_skill(&bot_dir(&e.data, 1), "w", &skill_text("w", "bot w"));
    let repo = e.data.join("repo");
    write_skill(
        &repo.join(".agents/skills"),
        "w",
        &skill_text("w", "repo w"),
    );
    write_skill(
        &repo.join(".omp/skills"),
        "w",
        &skill_text("w", "repo omp w"),
    );
    e.core
        .db
        .with(|c| {
            c.execute(
                "INSERT INTO projects(id, name, path, default_branch, created_at) VALUES (5, 'p', ?1, 'main', 0)",
                [repo.to_string_lossy()],
            )?;
            Ok(())
        })
        .unwrap();
    e.sync();
    let rows = e.rows();
    let summary = |view: View| -> Vec<(String, String, bool)> {
        resolve(&rows, view)
            .iter()
            .map(|r| {
                (
                    r.skill.name.clone(),
                    r.skill.description.clone(),
                    r.shadowed_by.is_none(),
                )
            })
            .collect()
    };
    let t = |n: &str, d: &str, wins: bool| (n.to_string(), d.to_string(), wins);

    // The bot's own view: no project skills (5.2).
    assert_eq!(
        summary(View {
            bot: Some(1),
            project: None
        }),
        [
            t("w", "bot w", true),
            t("x", "user x", true),
            t("x", "managed x", false),
            t("y", "managed y", true),
            t("z", "claude z", true),
            t("z", "agents z", false),
        ]
    );
    // A task of bot 1 in project 5: the repo wins, .agents before .omp.
    let task = summary(View {
        bot: Some(1),
        project: Some(5),
    });
    assert_eq!(
        &task[..3],
        [
            t("w", "repo w", true),
            t("w", "repo omp w", false),
            t("w", "bot w", false)
        ]
    );
    // Another bot sees neither bot 1's skills nor its managed ones.
    assert_eq!(
        summary(View {
            bot: Some(2),
            project: None
        }),
        [
            t("x", "user x", true),
            t("z", "claude z", true),
            t("z", "agents z", false)
        ]
    );

    // A disabled user skill still holds its name against the managed one.
    let user_x = e.row("x", Kind::Shared);
    e.core
        .db
        .with(|c| Ok(c.execute("UPDATE skills SET disabled = 1 WHERE id = ?1", [user_x.id])?))
        .unwrap();
    let rows = e.rows();
    let resolved = resolve(
        &rows,
        View {
            bot: Some(1),
            project: None,
        },
    );
    let xs: Vec<_> = resolved.iter().filter(|r| r.skill.name == "x").collect();
    assert_eq!(xs[0].skill.id, user_x.id);
    assert!(!xs[0].listed());
    assert_eq!(xs[1].shadowed_by, Some(user_x.id));
    assert!(!xs[1].listed());
}

#[test]
fn sync_tracks_additions_changes_and_removals() {
    let e = env();
    let claude = e.home.join(".claude/skills");
    write_skill(&claude, "a", &skill_text("a", "first"));
    write_skill(&claude, "b", &skill_text("b", "bee"));
    let r = e.sync();
    assert_eq!(r.added.len(), 2);
    assert_eq!(e.sync(), SyncReport::default(), "nothing changed");

    let a = e.row("a", Kind::External);
    write_skill(&claude, "a", &skill_text("a", "second"));
    let r = e.sync();
    assert_eq!(r.changed, [a.id]);
    let a2 = e.row("a", Kind::External);
    assert_eq!(a2.description, "second");
    assert_ne!(a2.hash, a.hash);

    let b = e.row("b", Kind::External);
    std::fs::remove_dir_all(claude.join("b")).unwrap();
    let r = e.sync();
    assert_eq!(r.missing, [b.id]);
    assert!(e.row("b", Kind::External).missing_at.is_some());
    assert_eq!(e.sync(), SyncReport::default(), "missing is reported once");

    write_skill(&claude, "b", &skill_text("b", "bee"));
    let r = e.sync();
    assert_eq!(r.returned, [b.id]);
    assert_eq!(e.row("b", Kind::External).missing_at, None);

    // Removing an external directory from the setting leaves its rows missing.
    e.core
        .db
        .set_setting(EXTERNAL_DIRS_KEY, &vec!["~/.agents/skills"])
        .unwrap();
    let r = e.sync();
    assert_eq!(r.missing, [a.id, b.id]);
}

#[test]
fn lock_follows_a_moved_skill_and_comes_back() {
    let e = env();
    let claude = e.home.join(".claude/skills");
    let agents = e.home.join(".agents/skills");
    write_skill(&claude, "keep", &skill_text("keep", "kept"));
    e.sync();
    let row = e.row("keep", Kind::External);
    e.lock(row.id);

    // Moved to another external directory, same content: the row (and its lock) follows.
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::rename(claude.join("keep"), agents.join("keep")).unwrap();
    let r = e.sync();
    assert_eq!(
        (r.moved.as_slice(), r.added.len(), r.missing.len()),
        ([row.id].as_slice(), 0, 0)
    );
    let moved = e.row("keep", Kind::External);
    assert_eq!(moved.id, row.id);
    assert!(moved.locked);
    assert_eq!(moved.dir, agents.join("keep").to_string_lossy());

    // Moved into the shared directory: the kind changes, the lock stays.
    std::fs::create_dir_all(shared_dir(&e.data)).unwrap();
    std::fs::rename(agents.join("keep"), shared_dir(&e.data).join("keep")).unwrap();
    let r = e.sync();
    assert_eq!(r.moved, [row.id]);
    let shared = e.row("keep", Kind::Shared);
    assert!(shared.locked);
    assert_eq!(shared.scope(), Scope::All);

    // Moved and edited: no carry-over; the old row stays, missing, still locked.
    let text = skill_text("keep", "edited");
    std::fs::remove_dir_all(shared_dir(&e.data).join("keep")).unwrap();
    write_skill(&claude, "keep", &text);
    let r = e.sync();
    assert_eq!(
        (r.added.len(), r.missing.as_slice()),
        (1, [row.id].as_slice())
    );
    let new = e.row("keep", Kind::External);
    assert!(!new.locked);
    let old = e.row("keep", Kind::Shared);
    assert!(old.locked && old.missing_at.is_some());

    // Back at the old path with the old content: the old row (and lock) returns.
    std::fs::remove_dir_all(claude.join("keep")).unwrap();
    write_skill(&shared_dir(&e.data), "keep", &skill_text("keep", "kept"));
    let r = e.sync();
    assert_eq!(
        (r.returned.as_slice(), r.missing.as_slice()),
        ([row.id].as_slice(), [new.id].as_slice())
    );
    assert!(e.row("keep", Kind::Shared).locked);
}

#[test]
fn lock_follows_the_most_recently_seen_row() {
    let e = env();
    let claude = e.home.join(".claude/skills");
    let agents = e.home.join(".agents/skills");
    let text = skill_text("dup", "same");
    write_skill(&claude, "dup", &text);
    write_skill(&shared_dir(&e.data), "dup", &text);
    e.sync();
    let older = e.row("dup", Kind::External);
    let recent = e.row("dup", Kind::Shared);
    e.lock(recent.id);
    std::fs::remove_dir_all(claude.join("dup")).unwrap();
    assert_eq!(e.sync().missing, [older.id]);
    // Both rows are gone now and both match; the one seen last follows.
    std::fs::remove_dir_all(shared_dir(&e.data).join("dup")).unwrap();
    write_skill(&agents, "dup", &text);
    let r = e.sync();
    assert_eq!(
        (r.moved.as_slice(), r.missing.as_slice()),
        ([recent.id].as_slice(), [].as_slice())
    );
    let rows: Vec<_> = e.rows().into_iter().filter(|s| s.name == "dup").collect();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|s| s.id == recent.id && s.locked && s.missing_at.is_none())
    );
    assert!(
        rows.iter()
            .any(|s| s.id == older.id && s.missing_at.is_some())
    );
}

#[test]
fn new_external_skills_can_start_locked() {
    let e = env();
    e.core.db.set_setting(LOCK_NEW_EXTERNAL_KEY, &true).unwrap();
    write_skill(
        &e.home.join(".claude/skills"),
        "ext",
        &skill_text("ext", "e"),
    );
    write_skill(&shared_dir(&e.data), "mine", &skill_text("mine", "m"));
    e.sync();
    assert!(e.row("ext", Kind::External).locked);
    assert!(!e.row("mine", Kind::Shared).locked);
}

/// Every path under `root` with its size, mtime and permissions (symlinks not followed).
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        let m = std::fs::symlink_metadata(&p).unwrap();
        out.insert(
            p.clone(),
            (m.len(), m.modified().unwrap(), m.permissions().mode()),
        );
        if m.is_dir() {
            for e in std::fs::read_dir(&p).unwrap() {
                stack.push(e.unwrap().path());
            }
        }
    }
    out
}

#[test]
fn sync_does_not_touch_skill_directories() {
    let e = env();
    let claude = e.home.join(".claude/skills");
    write_skill(&claude, "a", &skill_text("a", "x"));
    write_skill(&claude, "nodesc", "---\nname: nodesc\n---\n");
    write_skill(&bot_dir(&e.data, 1), "b", &skill_text("b", "y"));
    let home_before = snapshot(&e.home);
    let data_before = snapshot(&e.data);
    e.sync();
    e.sync();
    assert_eq!(snapshot(&e.home), home_before);
    assert_eq!(snapshot(&e.data), data_before);
    assert!(!shared_dir(&e.data).exists() && !managed_dir(&e.data).exists());
}
