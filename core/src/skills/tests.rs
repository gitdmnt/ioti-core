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
    /// The stand-ins of the ioti app's bots and projects (`testutil::App`).
    app: Arc<crate::agent::testutil::App>,
}

/// With the stand-ins of the ioti app's bots and projects registered (`testutil::app`).
fn env() -> Env {
    env_with(true)
}

/// With core's schema only and nothing registered.
fn env_core_only() -> Env {
    env_with(false)
}

fn env_with(app: bool) -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let core = Core::open_in_memory(
        data.clone(),
        Arc::new(ioti_router::ScriptedLlm::new([])),
        Arc::new(ioti_router::Catalog::from_models(vec![])),
    )
    .unwrap();
    let app = if app {
        let setup = crate::agent::testutil::turn_setup(&data);
        core.set_setup(Arc::new(crate::agent::testutil::Fixed(setup)))
            .unwrap();
        crate::agent::testutil::app(&core)
    } else {
        Default::default()
    };
    Env {
        _tmp: tmp,
        data,
        home,
        core,
        app,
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
    let e = env_core_only();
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
    if ioti_platform::fs::symlinks_allowed(&e.home) {
        ioti_platform::fs::symlink(claude.join("good"), agents.join("good")).unwrap();
    }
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
    // `skills-managed/` is not read any more.
    write_skill(
        &e.data.join("skills-managed/bot-3"),
        "auto",
        &skill_text("auto", "Auto"),
    );
    write_bundled(&e.data).unwrap();
    write_skill(
        &shared_dir(&e.data),
        "big",
        &format!(
            "{}{}\n",
            skill_text("big", "Big"),
            "x".repeat(SKILL_MAX_BYTES)
        ),
    );
    write_skill(
        &shared_dir(&e.data),
        "leaky",
        &format!(
            "{}token ghp_{}\n",
            skill_text("leaky", "Leaky"),
            "a".repeat(36)
        ),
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
            (crate::tools::slashed(rel), f)
        })
        .collect();
    assert_eq!(
        by_dir.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "data/bots/3/skills/bot-one",
            "data/repo/.claude/skills/repo-one",
            "data/skills-bundled/ioti-skill-writing",
            "data/skills/big",
            "data/skills/leaky",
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
    assert_eq!(
        (other.name.as_str(), other.problem.as_deref()),
        (
            "renamed",
            Some("name `renamed` does not match the directory `otherdir`")
        )
    );
    assert!(
        get("data/skills/big")
            .problem
            .as_deref()
            .is_some_and(|p| p.contains("the limit is 20000")),
    );
    assert!(
        get("data/skills/leaky")
            .problem
            .as_deref()
            .is_some_and(|p| p.contains("looks like a secret") && p.contains("`ghp_aaaa…`")),
    );
    assert_eq!(
        get("home/.claude/skills/when").description,
        "Base. When asked."
    );
    let bundled = get("data/skills-bundled/ioti-skill-writing");
    assert_eq!(
        (bundled.kind, bundled.scope, &bundled.problem),
        (Kind::Bundled, Scope::All, &None)
    );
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
    write_skill(&claude, "x", &skill_text("x", "claude x"));
    write_skill(&bot_dir(&e.data, 1), "y", &skill_text("y", "bot y"));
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
    e.app.project(5, &repo);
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
            project: None,
        }),
        [
            t("w", "bot w", true),
            t("x", "user x", true),
            t("x", "claude x", false),
            t("y", "bot y", true),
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
    // Another bot does not see bot 1's skills.
    assert_eq!(
        summary(View {
            bot: Some(2),
            project: None,
        }),
        [
            t("x", "user x", true),
            t("x", "claude x", false),
            t("z", "claude z", true),
            t("z", "agents z", false)
        ]
    );

    // A disabled skill still holds its name against a weaker one.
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
    let e = env_core_only();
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
    let e = env_core_only();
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
    assert_eq!(Path::new(&moved.dir), agents.join("keep"));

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
    let e = env_core_only();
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
    let e = env_core_only();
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
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, Option<u32>)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        let m = std::fs::symlink_metadata(&p).unwrap();
        out.insert(
            p.clone(),
            (m.len(), m.modified().unwrap(), ioti_platform::fs::mode(&m)),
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
    let e = env_core_only();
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
    assert!(!shared_dir(&e.data).exists() && !bundled_dir(&e.data).exists());
}

// ---------------------------------------------------------------------------------------------------------------
// Global skills end to end: the directory, the prompt list, reads, writes, precedence.

/// A bot of the stand-in (`testutil::App::bot`); the name is for the reader.
fn new_bot(e: &Env, _name: &str) -> crate::agent::testutil::AppBot {
    e.app.bot(&e.core)
}

/// The prefix of the default conversation of `bot`.
fn prefix_of(
    e: &Env,
    bot: &crate::agent::testutil::AppBot,
) -> anyhow::Result<crate::prefix::Prefix> {
    let t = bot.thread_id;
    crate::prefix::for_thread(&e.core, &e.core.turn_setup(t)?, t, None, true)
}

fn view(bot: i64) -> View {
    View {
        bot: Some(bot),
        project: None,
    }
}

fn section(e: &Env, bot: i64) -> String {
    render_section(&e.core, view(bot)).0
}

#[test]
fn start_makes_the_global_directory() {
    let e = env_core_only();
    assert!(!shared_dir(&e.data).exists());
    std::fs::create_dir_all(e.data.join("skill-versions/3/7")).unwrap();
    init(&e.core);
    assert!(shared_dir(&e.data).is_dir());
    assert!(
        !e.data.join("skill-versions").exists(),
        "the old versions go"
    );
    assert!(
        bundled_dir(&e.data)
            .join("ioti-skill-writing")
            .join(SKILL_FILE)
            .is_file()
    );
    // Starting again leaves what is there alone.
    write_skill(&shared_dir(&e.data), "kept", &skill_text("kept", "Kept"));
    init(&e.core);
    assert!(shared_dir(&e.data).join("kept").is_dir());
}

#[test]
fn every_bot_sees_a_global_skill_and_a_hand_placed_one_is_found() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    init(&e.core);
    assert_eq!(
        section(&e, b.id)
            .lines()
            .filter(|l| l.starts_with("- "))
            .collect::<Vec<_>>(),
        [
            "- ioti-skill-writing: How to create, change or rename a skill in IOTI (where it goes, the form the app checks, how to check it loads). Read it before you write any skill."
        ],
        "the bundled skill only"
    );

    // Put down by hand after the start; the next render scans.
    write_skill(
        &shared_dir(&e.data),
        "writing",
        &skill_text("writing", "How to write"),
    );
    for bot in [a.id, b.id] {
        let s = section(&e, bot);
        assert!(s.starts_with("# Skills\n"), "{s}");
        assert!(s.contains("- writing: How to write\n"), "{s}");
    }
    // A bot's own skill is its own.
    write_skill(
        &bot_dir(&e.data, a.id),
        "mine",
        &skill_text("mine", "Only A"),
    );
    assert!(section(&e, a.id).contains("- mine: Only A"));
    assert!(!section(&e, b.id).contains("mine"));
}

#[test]
fn a_bots_skill_beats_the_global_one_of_its_name_for_that_bot_only() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    write_skill(&shared_dir(&e.data), "x", &skill_text("x", "Global x"));
    write_skill(&bot_dir(&e.data, a.id), "x", &skill_text("x", "A's x"));
    assert!(section(&e, a.id).contains("- x: A's x"));
    assert!(!section(&e, a.id).contains("Global x"));
    assert!(section(&e, b.id).contains("- x: Global x"));

    let text = read(&e.core, view(a.id), None, "x", None).unwrap();
    assert!(text.contains("# x"), "{text}");
    assert_eq!(e.row("x", Kind::Bot).read_count, 1);
    assert_eq!(e.row("x", Kind::Shared).read_count, 0);
    read(&e.core, view(b.id), None, "x", None).unwrap();
    assert_eq!(e.row("x", Kind::Shared).read_count, 1);
}

#[test]
fn a_read_counts_and_returns_the_body_directory_and_files() {
    let e = env();
    let a = new_bot(&e, "A");
    let dir = write_skill(&shared_dir(&e.data), "doc", &skill_text("doc", "Docs"));
    std::fs::create_dir_all(dir.join("references")).unwrap();
    std::fs::write(dir.join("references/more.md"), "More text\n").unwrap();
    e.sync();
    e.core
        .db
        .with(|c| Ok(c.execute("UPDATE skills SET state = 'stale'", [])?))
        .unwrap();

    let text = read(&e.core, view(a.id), Some(7), "doc", None).unwrap();
    assert!(text.contains(&dir.display().to_string()), "{text}");
    assert!(text.contains("- references/more.md"), "{text}");
    assert!(text.contains("Body."), "{text}");
    assert!(
        !text.contains("description:"),
        "frontmatter is not returned: {text}"
    );
    let row = e.row("doc", Kind::Shared);
    assert_eq!((row.read_count, row.state.as_str()), (1, "active"));
    assert!(row.last_read_at.is_some());

    let more = read(
        &e.core,
        view(a.id),
        Some(7),
        "doc",
        Some("references/more.md"),
    )
    .unwrap();
    assert_eq!(more, "More text\n");
    assert_eq!(e.row("doc", Kind::Shared).read_count, 2);
    let (n, files): (i64, i64) = e
        .core
        .db
        .with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*), SUM(is_file) FROM skill_reads WHERE thread_id = 7 AND bot_id = ?1",
                [a.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((n, files), (2, 1));

    for bad in ["../outside", "/etc/passwd", "references/../../x", ""] {
        let r = read(&e.core, view(a.id), None, "doc", Some(bad));
        // An empty `file` means the skill itself.
        assert_eq!(r.is_ok(), bad.is_empty(), "{bad}: {r:?}");
    }
    let err = read(&e.core, view(a.id), None, "nope", None).unwrap_err();
    assert!(err.contains("Available: doc"), "{err}");
}

#[test]
fn a_link_out_of_the_skill_directory_is_not_followed() {
    let e = env();
    let a = new_bot(&e, "A");
    let dir = write_skill(&shared_dir(&e.data), "doc", &skill_text("doc", "Docs"));
    let secret = e.home.join("secret.txt");
    std::fs::write(&secret, "secret").unwrap();
    if !ioti_platform::fs::symlinks_allowed(&e.home) {
        return;
    }
    ioti_platform::fs::symlink(&secret, dir.join("leak.md")).unwrap();
    let err = read(&e.core, view(a.id), None, "doc", Some("leak.md")).unwrap_err();
    assert!(err.contains("outside"), "{err}");
}

#[test]
fn a_disabled_skill_is_neither_listed_nor_read_and_keeps_its_name() {
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(&shared_dir(&e.data), "x", &skill_text("x", "Global x"));
    write_skill(
        &e.home.join(".claude/skills"),
        "x",
        &skill_text("x", "External x"),
    );
    e.sync();
    set_disabled(&e.core, e.row("x", Kind::Shared).id, true).unwrap();
    assert_eq!(section(&e, a.id), "");
    assert!(
        read(&e.core, view(a.id), None, "x", None)
            .unwrap_err()
            .contains("switched off")
    );
}

#[test]
fn the_list_keeps_names_and_cuts_descriptions_to_the_budget() {
    let e = env_core_only();
    let long = "d".repeat(900);
    for i in 0..30 {
        write_skill(
            &shared_dir(&e.data),
            &format!("skill-{i:02}"),
            &skill_text(&format!("skill-{i:02}"), &long),
        );
    }
    e.sync();
    let all = e.rows();
    let s = list_section(&all, View::default());
    assert!(
        s.chars().count() < LIST_BUDGET_CHARS + 300,
        "{}",
        s.chars().count()
    );
    for i in 0..30 {
        assert!(s.contains(&format!("- skill-{i:02}")), "names stay");
    }
    // Under the budget, a description is cut at 250 characters.
    let few = &all[..3];
    let s = list_section(few, View::default());
    assert!(
        s.contains(&"d".repeat(249)) && !s.contains(&"d".repeat(251)),
        "{s}"
    );
}

#[tokio::test]
async fn the_tool_reads_a_skill_written_as_a_file() {
    use crate::agent::ToolCx;
    let e = env();
    let a = new_bot(&e, "A");
    let cx = ToolCx {
        thread_id: a.thread_id,
        cwd: e.data.clone(),
        cancel: Default::default(),
        spill_dir: None,
        model: None,
        writable: Vec::new(),
    };
    let skill = crate::tools::skill_tool(&e.core, a.id, None);
    let text = |o: &crate::agent::ToolOutput| match &o.content[0] {
        ioti_router::Content::Text { text } => text.clone(),
        _ => unreachable!(),
    };
    // Written after the last scan: `skill` scans again before giving up.
    write_skill(&shared_dir(&e.data), "tip", &skill_text("tip", "A tip"));
    let out = skill.call(serde_json::json!({"name": "tip"}), &cx).await;
    assert!(
        !out.is_error && text(&out).contains("Body."),
        "{}",
        text(&out)
    );
}

#[test]
fn bot_and_sub_agent_prefixes_carry_the_list_in_its_place() {
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(
        &shared_dir(&e.data),
        "writing",
        &skill_text("writing", "How to write"),
    );
    let p = prefix_of(&e, &a).unwrap();
    let names: Vec<_> = p.hashes.keys().cloned().collect();
    assert!(names.contains(&"skills".to_string()), "{names:?}");
    let at = |name: &str| p.blocks.iter().position(|b| b.text.contains(name));
    let (user_at, skills_at) = (at("# Skills"), at("- writing: How to write"));
    assert_eq!(user_at, skills_at);
    assert!(skills_at.is_some());
}

#[test]
fn entries_tell_a_hidden_skill_from_one_overridden_for_a_bot() {
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(&bot_dir(&e.data, a.id), "x", &skill_text("x", "A's x"));
    write_skill(&shared_dir(&e.data), "x", &skill_text("x", "Global x"));
    write_skill(
        &e.home.join(".claude/skills"),
        "x",
        &skill_text("x", "External x"),
    );
    e.sync();
    let all = entries(e.rows());
    let of = |kind| all.iter().find(|s| s.skill.kind == kind).unwrap();
    let (bot, shared, ext) = (of(Kind::Bot), of(Kind::Shared), of(Kind::External));
    assert_eq!(
        (bot.shadowed_by, bot.overridden_by.is_empty()),
        (None, true)
    );
    assert_eq!(
        (shared.shadowed_by, shared.overridden_by.clone()),
        (None, vec![bot.skill.id])
    );
    assert_eq!(ext.shadowed_by, Some(shared.skill.id));
}

/// Mid-epoch changes (5.4): told once each, against the frozen list and then against what was told; a new epoch's
/// list has them, and a snapshot from before the listing was stored takes the current one silently.
#[test]
fn changes_mid_epoch_are_told_once() {
    let e = env();
    let a = new_bot(&e, "A");
    let shared = shared_dir(&e.data);
    write_skill(&shared, "keep", &skill_text("keep", "Kept"));
    write_skill(&shared, "edit", &skill_text("edit", "Old words"));
    write_skill(&shared, "drop", &skill_text("drop", "Dropped"));
    let tell = || notice(&e.core, a.thread_id, view(a.id)).unwrap();
    assert_eq!(tell(), None, "no snapshot yet: the next prompt lists all");
    let p = prefix_of(&e, &a).unwrap();
    assert_eq!(tell(), None);

    write_skill(&shared, "edit", &skill_text("edit", "New words"));
    std::fs::remove_dir_all(shared.join("drop")).unwrap();
    write_skill(&shared, "add", &skill_text("add", "Added"));
    let text = tell().unwrap();
    assert!(
        text.ends_with(
            "\n- new: add: Added\n- new description: edit: New words\n- gone (no longer available): drop\n</system-input>"
        ),
        "{text}"
    );
    assert_eq!(tell(), None, "told once");
    // A skill switched off leaves the list like a removed one.
    let id = e.row("keep", Kind::Shared).id;
    e.core
        .db
        .with(|c| Ok(c.execute("UPDATE skills SET disabled = 1 WHERE id = ?1", [id])?))
        .unwrap();
    assert!(
        tell()
            .unwrap()
            .contains("\n- gone (no longer available): keep\n")
    );
    assert_eq!(prefix_of(&e, &a).unwrap(), p, "prefix untouched");

    crate::thread::bump_epoch(&e.core, a.thread_id).unwrap();
    let p = prefix_of(&e, &a).unwrap();
    assert!(p.blocks.iter().any(|b| b.text.contains("- add: Added")));
    assert_eq!(tell(), None);

    e.core
        .db
        .with(|c| Ok(c.execute("UPDATE prefix_snapshots SET skills = NULL", [])?))
        .unwrap();
    write_skill(&shared, "late", &skill_text("late", "Late"));
    assert_eq!(tell(), None, "no stored listing: taken as it is now");
    std::fs::remove_dir_all(shared.join("late")).unwrap();
    assert!(
        tell()
            .unwrap()
            .contains("- gone (no longer available): late")
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The user's switches, the checks of a changed file, renaming.

#[test]
fn the_users_switches_pin_and_lock() {
    let e = env();
    write_skill(&shared_dir(&e.data), "g", &skill_text("g", "Global"));
    e.sync();
    let id = e.row("g", Kind::Shared).id;
    set_pinned(&e.core, id, true).unwrap();
    set_locked(&e.core, id, true).unwrap();
    set_disabled(&e.core, id, true).unwrap();
    let g = e.row("g", Kind::Shared);
    assert!(g.pinned && g.locked && g.disabled);
    assert!(set_locked(&e.core, 9_999, true).is_err());
}

/// A skill written with the file tools is checked at the next scan when its hash changed: a broken one leaves
/// the list with the reason, a fixed one comes back, and a file that broke no rule before keeps loading while
/// its text stays the same.
#[test]
fn a_changed_skill_is_checked_at_the_next_scan() {
    let e = env();
    let a = new_bot(&e, "A");
    let dir = write_skill(&bot_dir(&e.data, a.id), "tip", &skill_text("tip", "A tip"));
    e.sync();
    let id = e.row("tip", Kind::Bot).id;
    assert!(section(&e, a.id).contains("- tip: A tip"));

    // Broken by hand: out of the list, the reason in `problem` and in `skill`'s answer.
    std::fs::write(dir.join(SKILL_FILE), skill_text("tips", "A tip")).unwrap();
    let report = e.sync();
    assert_eq!(report.changed, [id]);
    let row = e.row("tips", Kind::Bot);
    assert_eq!(row.id, id, "the same row");
    assert_eq!(
        row.problem.as_deref(),
        Some("name `tips` does not match the directory `tip`")
    );
    assert!(!section(&e, a.id).contains("tip"));
    let err = read(&e.core, view(a.id), None, "tips", None).unwrap_err();
    assert!(
        err.contains("does not load: name `tips` does not match"),
        "{err}"
    );

    // A secret, then too large.
    let secret = format!("{}key AKIA{}\n", skill_text("tip", "A tip"), "A".repeat(16));
    std::fs::write(dir.join(SKILL_FILE), secret).unwrap();
    e.sync();
    assert!(
        e.row("tip", Kind::Bot)
            .problem
            .unwrap()
            .contains("looks like a secret")
    );
    let big = format!(
        "{}{}\n",
        skill_text("tip", "A tip"),
        "x".repeat(SKILL_MAX_BYTES)
    );
    std::fs::write(dir.join(SKILL_FILE), &big).unwrap();
    e.sync();
    assert!(
        e.row("tip", Kind::Bot)
            .problem
            .unwrap()
            .contains("the limit is 20000")
    );

    // Fixed: back in the list, counted as changed in place.
    std::fs::write(dir.join(SKILL_FILE), skill_text("tip", "A better tip")).unwrap();
    e.sync();
    let row = e.row("tip", Kind::Bot);
    assert_eq!(row.problem, None);
    assert!(row.patch_count >= 4 && row.updated_at.is_some());
    assert!(section(&e, a.id).contains("- tip: A better tip"));

    // A row that loads keeps loading while its text stays (the checks came after it was written).
    std::fs::write(dir.join(SKILL_FILE), &big).unwrap();
    let hash = sha256_hex(big.as_bytes());
    e.core
        .db
        .with(|c| {
            Ok(c.execute(
                "UPDATE skills SET hash = ?2, problem = NULL WHERE id = ?1",
                rusqlite::params![id, hash],
            )?)
        })
        .unwrap();
    e.sync();
    assert_eq!(e.row("tip", Kind::Bot).problem, None);
}

/// The bundled skill is written at start, loads for everyone, and is written again when it is changed or gone.
#[test]
fn the_bundled_skill_is_written_and_listed() {
    let e = env();
    let a = new_bot(&e, "A");
    write_bundled(&e.data).unwrap();
    let file = bundled_dir(&e.data)
        .join("ioti-skill-writing")
        .join(SKILL_FILE);
    let text = std::fs::read_to_string(&file).unwrap();
    // The data directory is written with `/` on Windows too: the skill puts it into a bash command.
    let data = e.data.to_string_lossy().replace('\\', "/");
    assert!(text.contains(&format!("{data}/skills/<name>/")), "{text}");
    assert!(!text.contains("{{DATA_DIR}}"));
    std::fs::create_dir_all(bundled_dir(&e.data).join("old-bundle")).unwrap();
    std::fs::write(&file, "changed").unwrap();
    write_bundled(&e.data).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    assert!(!bundled_dir(&e.data).join("old-bundle").exists());
    e.sync();
    let row = e.row("ioti-skill-writing", Kind::Bundled);
    assert_eq!((row.scope(), &row.problem), (Scope::All, &None));
    assert!(section(&e, a.id).contains("- ioti-skill-writing: How to create"));
    // The script that applies the same rules says ok for it.
    let check = bundled_dir(&e.data).join("ioti-skill-writing/scripts/check.py");
    if let Some(python) = crate::mcp::tests::python() {
        let out = ioti_platform::process::command(python)
            .arg(&check)
            .arg(file.parent().unwrap())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    // A skill of the user's of the same name wins.
    write_skill(
        &shared_dir(&e.data),
        "ioti-skill-writing",
        &skill_text("ioti-skill-writing", "Mine"),
    );
    e.sync();
    assert!(section(&e, a.id).contains("- ioti-skill-writing: Mine"));
}

#[test]
fn external_directories_are_turned_on_and_off_and_rows_keep_their_lock() {
    let mut e = env();
    e.core = Core::open_in_memory_at_home(e.data.clone(), e.home.clone());
    let core = e.core.clone();
    write_skill(
        &e.home.join(".claude/skills"),
        "ext",
        &skill_text("ext", "External"),
    );
    sync(&core).unwrap();
    let id = core
        .db
        .with(|c| list(c))
        .unwrap()
        .into_iter()
        .find(|s| s.name == "ext")
        .unwrap()
        .id;
    set_locked(&core, id, true).unwrap();
    let choices = external_dir_choices(&core).unwrap();
    assert_eq!(choices.len(), EXTERNAL_DIRS_KNOWN.len());
    assert!(choices[0].on && choices[0].exists && !choices[2].on);

    set_external_dir(&core, "~/.claude/skills", false).unwrap();
    let row = core.db.with(|c| get(c, id)).unwrap().unwrap();
    assert!(row.missing_at.is_some());
    assert_eq!(external_dirs(&core).unwrap(), ["~/.agents/skills"]);
    set_external_dir(&core, "~/.claude/skills", true).unwrap();
    let row = core.db.with(|c| get(c, id)).unwrap().unwrap();
    assert!(row.missing_at.is_none() && row.locked);
    assert_eq!(
        external_dirs(&core).unwrap(),
        ["~/.claude/skills", "~/.agents/skills"]
    );
    assert!(set_external_dir(&core, "relative/dir", true).is_err());
}

/// The directories made from `~/...` and from a repository are stored and shown: they are written the way the
/// system writes paths, with none of the `/` of the constants left on Windows.
#[test]
fn skill_directories_are_in_the_systems_separators() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let want = dir_str(&home.join(".claude").join("skills"));
    let expanded = |path: &str| expand(path, Some(home)).map(|p| dir_str(&p));
    assert_eq!(expanded("~/.claude/skills"), Some(want.clone()));
    assert_eq!(
        expanded(&format!("~{}.claude/skills", std::path::MAIN_SEPARATOR)),
        Some(want.clone())
    );
    assert_eq!(expanded("~"), Some(dir_str(home)));
    assert_eq!(expanded(&want), Some(want.clone()));
    assert_eq!(expanded("~other/skills"), None);
    assert_eq!(expand("~/.claude/skills", None), None);
    assert_eq!(dir_str(&repo_roots(1, home)[1].dir), want);
}

#[test]
fn each_bots_list_size_is_counted() {
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(&shared_dir(&e.data), "w", &skill_text("w", "Write"));
    sync(&e.core).unwrap();
    let sizes = list_sizes(&e.core, &[a.id]).unwrap();
    assert_eq!(sizes.len(), 1);
    assert_eq!(sizes[0].bot_id, a.id);
    assert_eq!(sizes[0].chars, section(&e, a.id).chars().count());
    let p = peek(&e.core, e.row("w", Kind::Shared).id).unwrap();
    assert!(p.text.starts_with("---\nname: w"));
    assert_eq!(e.row("w", Kind::Shared).read_count, 0);
}

// ---------------------------------------------------------------------------------------------------------------
// The user's skills, external and repository skills, and renaming (SK-P1).

/// Project 1 with its main checkout at `repo` and the skill `.claude/skills/<name>` in it.
fn repo_skill(e: &Env, repo: &Path, name: &str) -> Skill {
    write_skill(
        &repo.join(".claude/skills"),
        name,
        &skill_text(name, "From the repository"),
    );
    e.app.project(1, repo);
    e.sync();
    e.row(name, Kind::Repo)
}

/// A task of bot `bot` in project 1 working in a worktree (a directory git would call one) that holds a copy of
/// the repository's skills. Returns the task's thread and the worktree.
fn task_in_worktree(e: &Env, bot: i64, repo: &Path) -> (i64, PathBuf) {
    let tree = e.data.join("wt");
    std::fs::create_dir_all(tree.join(".git")).unwrap();
    for entry in std::fs::read_dir(repo.join(".claude/skills"))
        .unwrap()
        .flatten()
    {
        let to = tree.join(".claude/skills").join(entry.file_name());
        std::fs::create_dir_all(&to).unwrap();
        std::fs::copy(entry.path().join(SKILL_FILE), to.join(SKILL_FILE)).unwrap();
    }
    let task = crate::thread::create(&e.core, None).unwrap();
    e.app.task(task, bot, Some(1));
    e.app.worktree(1, task, &tree);
    (task, tree)
}

/// 4.2: a task that works in a worktree reads its repository's skills from that worktree; another conversation
/// reads the main checkout.
#[test]
fn a_task_reads_its_repositorys_skills_from_its_worktree() {
    let e = env();
    let a = new_bot(&e, "A");
    let repo = e.data.join("repo");
    let r = repo_skill(&e, &repo, "r");
    let (task, tree) = task_in_worktree(&e, a.id, &repo);
    std::fs::write(
        tree.join(".claude/skills/r").join(SKILL_FILE),
        std::fs::read_to_string(Path::new(&r.dir).join(SKILL_FILE))
            .unwrap()
            .replace("Body.", "Body of the branch."),
    )
    .unwrap();
    let view = View {
        bot: Some(a.id),
        project: Some(1),
    };
    let own = read(&e.core, view, Some(task), "r", None).unwrap();
    assert!(
        own.contains("Body of the branch.") && own.contains(&dir_str(&tree)),
        "{own}"
    );
    let other = read(&e.core, view, Some(a.thread_id), "r", None).unwrap();
    assert!(
        other.contains("Body.") && !other.contains("of the branch"),
        "{other}"
    );
}

#[test]
fn names_are_replaced_as_whole_names_only() {
    assert_eq!(
        replace_name(
            "Use `old-way`, /old-way and skill(old-way). old-way",
            "old-way",
            "new"
        ),
        Some("Use `new`, /new and skill(new). new".into())
    );
    assert_eq!(
        replace_name("old-way-2 my-old-way old-ways xold-way", "old-way", "new"),
        None
    );
    assert_eq!(
        replace_name("old-wayold-way old-way", "old-way", "n"),
        Some("old-wayold-way n".into())
    );
    assert_eq!(replace_name("Old-Way", "old-way", "n"), None);
}

/// 7.8: a rename moves the directory, sets the frontmatter's `name`, keeps the row (the user's switches and the
/// reads come along) and rewrites the old name in the other skills that could be seen with it. A repository's
/// skill that names it is left as it is and reported. The lock does not stop it.
#[test]
fn a_rename_keeps_the_row_and_rewrites_references() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    let own = bot_dir(&e.data, a.id);
    write_skill(
        &own,
        "old-way",
        "---\ndescription: The way\nlicense: MIT\nname: old-way\n---\nBody.\n",
    );
    let user = write_skill(
        &shared_dir(&e.data),
        "user",
        &format!("{}Read `old-way` first.\n", skill_text("user", "Uses it")),
    );
    std::fs::create_dir_all(user.join("references")).unwrap();
    std::fs::write(user.join("references/more.md"), "skill(old-way)\n").unwrap();
    let theirs = write_skill(
        &bot_dir(&e.data, b.id),
        "theirs",
        &format!("{}old-way\n", skill_text("theirs", "B's")),
    );
    let repo = e.data.join("repo");
    write_skill(
        &repo.join(".claude/skills"),
        "in-repo",
        &format!("{}Then old-way.\n", skill_text("in-repo", "Repo")),
    );
    e.app.project(1, &repo);
    e.sync();
    let before = e.row("old-way", Kind::Bot);
    set_pinned(&e.core, before.id, true).unwrap();
    set_locked(&e.core, before.id, true).unwrap();
    read(&e.core, view(a.id), Some(a.thread_id), "old-way", None).unwrap();

    let done = rename(&e.core, &e.row("old-way", Kind::Bot), "new-way").unwrap();
    let s = &done.skill;
    assert_eq!(s.id, before.id);
    assert_eq!(s.name, "new-way");
    assert_eq!(s.dir, dir_str(&own.join("new-way")));
    assert!(s.pinned && s.locked && s.read_count == 1 && s.problem.is_none());
    assert!(!own.join("old-way").exists());
    assert_eq!(
        std::fs::read_to_string(own.join("new-way").join(SKILL_FILE)).unwrap(),
        "---\ndescription: The way\nlicense: MIT\nname: new-way\n---\nBody.\n"
    );
    let reads: i64 = e
        .core
        .db
        .with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM skill_reads WHERE skill_id = ?1",
                [s.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(reads, 1);
    assert_eq!(done.fixed, ["user", "user/references/more.md"]);
    assert_eq!(done.unfixed, ["in-repo"]);
    assert!(
        std::fs::read_to_string(user.join(SKILL_FILE))
            .unwrap()
            .contains("Read `new-way` first.")
    );
    assert_eq!(
        std::fs::read_to_string(user.join("references/more.md")).unwrap(),
        "skill(new-way)\n"
    );
    assert!(
        std::fs::read_to_string(theirs.join(SKILL_FILE))
            .unwrap()
            .ends_with("old-way\n"),
        "another bot's skill does not see it"
    );
    assert_eq!(e.rows().len(), 4, "no new row");
    assert!(read(&e.core, view(a.id), None, "old-way", None).is_err());
    assert!(read(&e.core, view(a.id), None, "new-way", None).is_ok());

    // Refused: a bad name, the same name, a name in use, a repository's skill.
    let s = e.row("new-way", Kind::Bot);
    assert!(rename(&e.core, &s, "Bad").is_err());
    assert!(rename(&e.core, &s, "new-way").is_err());
    assert!(rename(&e.core, &s, "user").is_err());
    let r = e.row("in-repo", Kind::Repo);
    assert!(rename(&e.core, &r, "elsewhere").is_err());
}

/// The `skill` tool renames with `action: rename`; in a channel it only reads.
#[tokio::test]
async fn the_tool_renames_outside_a_channel_only() {
    use crate::agent::ToolCx;
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(&bot_dir(&e.data, a.id), "tip", &skill_text("tip", "A tip"));
    e.sync();
    let cx = ToolCx {
        thread_id: a.thread_id,
        cwd: e.data.clone(),
        cancel: Default::default(),
        spill_dir: None,
        model: None,
        writable: Vec::new(),
    };
    let tool = crate::tools::skill_tool(&e.core, a.id, None);
    let def = tool.def();
    assert!(def.parameters["properties"]["action"].is_object());
    assert!(def.description.contains("ioti-skill-writing"));
    let out = tool
        .call(
            serde_json::json!({"name": "tip", "action": "rename", "new_name": "hint"}),
            &cx,
        )
        .await;
    assert!(!out.is_error, "{out:?}");
    assert!(e.rows().iter().any(|s| s.name == "hint"));

    let place = crate::thread::Channel {
        platform: "discord".into(),
        address: "1/c".into(),
        label: "#general".into(),
    };
    let turn = crate::tools::Turn {
        thread_id: a.thread_id,
        channel: Some(&place),
        speakers: &[],
    };
    let channel = e.core.tools.make("skill", &e.core, &turn).unwrap();
    let def = channel.def();
    assert!(def.parameters["properties"].get("action").is_none());
    let out = channel
        .call(
            serde_json::json!({"name": "hint", "action": "rename", "new_name": "x"}),
            &cx,
        )
        .await;
    assert!(out.is_error);
    assert!(e.rows().iter().any(|s| s.name == "hint"));
}
