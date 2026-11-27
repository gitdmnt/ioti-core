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
            project: None,
            ..Default::default()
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
        ..Default::default()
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
            project: None,
            ..Default::default()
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
            ..Default::default()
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

// ---------------------------------------------------------------------------------------------------------------
// Global skills end to end: the directory, the prompt list, reads, writes, precedence.

fn new_bot(e: &Env, name: &str) -> crate::bots::Bot {
    crate::bots::create(
        &e.core,
        &crate::bots::BotInput {
            name: name.into(),
            model: "test/m".into(),
            ..Default::default()
        },
    )
    .unwrap()
}

fn view(bot: i64) -> View {
    View {
        bot: Some(bot),
        project: None,
        ..Default::default()
    }
}

fn section(e: &Env, bot: i64) -> String {
    render_section(&e.core, view(bot)).0
}

#[test]
fn start_makes_the_global_directory() {
    let e = env();
    assert!(!shared_dir(&e.data).exists());
    init(&e.core);
    assert!(shared_dir(&e.data).is_dir());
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
    assert_eq!(section(&e, a.id), "", "no skills, no section");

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

/// A `chat` place's view (`own_only`, design-multi-speaker 5.2) sees the bot's own skills and no global one.
#[test]
fn an_own_only_view_sees_the_bots_own_skills_alone() {
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(
        &shared_dir(&e.data),
        "writing",
        &skill_text("writing", "Global"),
    );
    write_skill(
        &bot_dir(&e.data, a.id),
        "mine",
        &skill_text("mine", "Only A"),
    );
    let own = View {
        own_only: true,
        ..view(a.id)
    };
    let s = render_section(&e.core, own).0;
    assert!(
        s.contains("- mine: Only A") && !s.contains("writing"),
        "{s}"
    );
    assert!(section(&e, a.id).contains("- writing: Global"));
    assert!(read(&e.core, own, None, "writing", None).is_err());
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
    std::os::unix::fs::symlink(&secret, dir.join("leak.md")).unwrap();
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
    let e = env();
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

#[test]
fn a_bot_creates_a_skill_for_itself_or_for_every_bot_and_the_other_checks_hold() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    let mine = create(
        &e.core,
        Target::Bot(a.id),
        Actor::Bot(a.id),
        "mine",
        "A's \"own\" way",
        "# Mine\n\nSteps.",
        None,
    )
    .unwrap();
    assert_eq!((mine.kind, mine.scope()), (Kind::Bot, Scope::Bot(a.id)));
    assert_eq!(mine.description, "A's \"own\" way");
    let all = create(
        &e.core,
        Target::Shared,
        Actor::Bot(a.id),
        "everyone",
        "Shared way",
        "Body",
        None,
    )
    .unwrap();
    assert_eq!((all.kind, all.scope()), (Kind::Shared, Scope::All));
    assert!(shared_dir(&e.data).join("everyone/SKILL.md").is_file());

    assert!(read(&e.core, view(b.id), None, "everyone", None).is_ok());
    assert!(read(&e.core, view(b.id), None, "mine", None).is_err());

    // Same name as a skill the target sees; bad names and empty parts.
    let err = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "everyone",
        "d",
        "b",
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("used by the user's shared skill"),
        "{err}"
    );
    let err = create(
        &e.core,
        Target::Bot(b.id),
        Actor::Bot(b.id),
        "everyone",
        "d",
        "b",
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("used by the user's shared skill"),
        "{err}"
    );
    for (n, d, body) in [
        ("Bad Name", "d", "b"),
        ("../x", "d", "b"),
        ("ok", " ", "b"),
        ("ok", "d", ""),
    ] {
        assert!(
            create(&e.core, Target::Shared, Actor::User, n, d, body, None).is_err(),
            "{n:?}"
        );
    }
    assert!(
        create(
            &e.core,
            Target::Shared,
            Actor::User,
            "big",
            "d",
            &"x".repeat(SKILL_MAX_BYTES),
            None
        )
        .is_err()
    );
    assert!(
        create(
            &e.core,
            Target::Bot(999),
            Actor::User,
            "orphan",
            "d",
            "b",
            None
        )
        .is_err()
    );
}

#[test]
fn patching_is_checked_and_locks_and_owners_are_respected() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    let s = create(
        &e.core,
        Target::Shared,
        Actor::Bot(a.id),
        "g",
        "Global",
        "Step one.",
        None,
    )
    .unwrap();
    let after = patch(
        &e.core,
        Actor::Bot(b.id),
        &s,
        None,
        "Step one.",
        "Step two.",
    )
    .unwrap();
    assert_eq!(after.patch_count, 1);
    assert!(
        std::fs::read_to_string(format!("{}/SKILL.md", s.dir))
            .unwrap()
            .contains("Step two.")
    );

    // Not once, not at all, a changed name, a lost frontmatter.
    let g = e.row("g", Kind::Shared);
    assert!(patch(&e.core, Actor::User, &g, None, "nothing like this", "x").is_err());
    assert!(patch(&e.core, Actor::User, &g, None, "name: g", "name: h").is_err());
    assert!(patch(&e.core, Actor::User, &g, None, "---\nname", "--\nname").is_err());
    assert!(patch(&e.core, Actor::User, &g, None, "", "x").is_err());

    // One bot's skill is not another's to change.
    let mine = create(
        &e.core,
        Target::Bot(a.id),
        Actor::Bot(a.id),
        "mine",
        "Mine",
        "Text",
        None,
    )
    .unwrap();
    assert!(patch(&e.core, Actor::Bot(b.id), &mine, None, "Text", "Other").is_err());
    assert!(patch(&e.core, Actor::Bot(a.id), &mine, None, "Text", "Other").is_ok());

    // A locked skill takes nothing from a bot; the user's own writes still go through (7.4).
    e.lock(g.id);
    let g = e.row("g", Kind::Shared);
    assert!(
        patch(&e.core, Actor::Bot(a.id), &g, None, "Step two.", "x")
            .unwrap_err()
            .to_string()
            .contains("locked")
    );
    assert!(write_file(&e.core, Actor::Bot(a.id), &g, "references/a.md", "x").is_err());
    assert!(write_file(&e.core, Actor::User, &g, "references/a.md", "x").is_ok());

    // A repository skill is not written here: not by the user, not by a bot (the review fixes it in a task's
    // worktree, `the_review_fixes_a_repository_skill_in_the_tasks_worktree_only`).
    let repo = e.data.join("repo");
    let r = repo_skill(&e, &repo, "r");
    let err = patch(&e.core, Actor::User, &r, None, "Body.", "x").unwrap_err();
    assert!(err.to_string().contains("repository skill"), "{err}");
    assert!(patch(&e.core, Actor::Bot(a.id), &r, None, "Body.", "x").is_err());
    assert!(skill_file(&r).contains("Body."));
}

#[test]
fn supporting_files_are_written_under_references_only() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Text",
        None,
    )
    .unwrap();
    write_file(&e.core, Actor::User, &s, "references/a.md", "A\n").unwrap();
    assert_eq!(
        std::fs::read_to_string(format!("{}/references/a.md", s.dir)).unwrap(),
        "A\n"
    );
    patch(&e.core, Actor::User, &s, Some("references/a.md"), "A", "B").unwrap();
    assert_eq!(
        std::fs::read_to_string(format!("{}/references/a.md", s.dir)).unwrap(),
        "B\n"
    );
    for bad in [
        "a.md",
        "references/../SKILL.md",
        "references/a.sh",
        "/etc/x.md",
        "references/.md",
    ] {
        assert!(
            write_file(&e.core, Actor::User, &s, bad, "x").is_err(),
            "{bad}"
        );
    }
    remove_file(&e.core, Actor::User, &s, "references/a.md").unwrap();
    assert!(!Path::new(&s.dir).join("references/a.md").exists());
    assert!(remove_file(&e.core, Actor::User, &s, "SKILL.md").is_err());
}

#[test]
fn a_bots_skill_moves_to_the_global_directory_with_its_row() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    let s = create(
        &e.core,
        Target::Bot(a.id),
        Actor::Bot(a.id),
        "mine",
        "Mine",
        "Text",
        None,
    )
    .unwrap();
    read(&e.core, view(a.id), None, "mine", None).unwrap();
    let moved = move_to_shared(&e.core, s.id).unwrap();
    assert_eq!(
        (moved.id, moved.kind, moved.scope()),
        (s.id, Kind::Shared, Scope::All)
    );
    assert_eq!(moved.read_count, 1);
    assert!(!bot_dir(&e.data, a.id).join("mine").exists());
    assert!(read(&e.core, view(b.id), None, "mine", None).is_ok());
    // Only a bot's own skill moves, and not onto a name taken.
    assert!(move_to_shared(&e.core, moved.id).is_err());
    let again = create(
        &e.core,
        Target::Bot(a.id),
        Actor::Bot(a.id),
        "mine",
        "Mine",
        "Text",
        None,
    );
    assert!(
        again.is_err(),
        "a global skill of that name is visible to the bot"
    );
}

#[tokio::test]
async fn the_tools_read_and_write_for_a_bot() {
    use crate::agent::ToolCx;
    let e = env();
    let a = new_bot(&e, "A");
    let cx = ToolCx {
        thread_id: a.thread_id,
        cwd: e.data.clone(),
        cancel: Default::default(),
        spill_dir: None,
        web: None,
    };
    let manage = crate::tools::skill_manage_tool(&e.core, a.id);
    let skill = crate::tools::skill_tool(&e.core, a.id, None);
    let text = |o: &crate::agent::ToolOutput| match &o.content[0] {
        router::Content::Text { text } => text.clone(),
        _ => unreachable!(),
    };
    let out = manage
        .call(
            serde_json::json!({"action": "create", "name": "tip", "scope": "global", "description": "A tip", "body": "Do it."}),
            &cx,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    assert!(shared_dir(&e.data).join("tip/SKILL.md").is_file());
    let out = skill.call(serde_json::json!({"name": "tip"}), &cx).await;
    assert!(
        !out.is_error && text(&out).contains("Do it."),
        "{}",
        text(&out)
    );
    let out = manage
        .call(
            serde_json::json!({"action": "create", "name": "tip", "description": "d", "body": "b"}),
            &cx,
        )
        .await;
    assert!(out.is_error);
    let out = manage
        .call(serde_json::json!({"action": "create", "name": "mine", "description": "d", "body": "b"}), &cx)
        .await;
    assert!(
        !out.is_error && text(&out).contains("bots/"),
        "default scope is the bot's: {}",
        text(&out)
    );
    let out = manage
        .call(serde_json::json!({"action": "patch", "name": "tip", "old": "Do it.", "new": "Do that."}), &cx)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let out = skill.call(serde_json::json!({"name": "tip"}), &cx).await;
    assert!(text(&out).contains("Do that."));
    assert_eq!(e.row("tip", Kind::Shared).read_count, 2);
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
    let p = crate::prefix::for_bot(&e.core, &a).unwrap();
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

fn skill_file(s: &Skill) -> String {
    std::fs::read_to_string(Path::new(&s.dir).join(SKILL_FILE)).unwrap()
}

#[test]
fn a_global_skill_patched_by_a_bot_is_put_back_by_the_user() {
    let e = env();
    let a = new_bot(&e, "A");
    let s = create(
        &e.core,
        Target::Shared,
        Actor::Bot(a.id),
        "g",
        "Global",
        "Step one.",
        None,
    )
    .unwrap();
    let first = skill_file(&s);
    let patched = patch(
        &e.core,
        Actor::Bot(a.id),
        &s,
        None,
        "Step one.",
        "Step two.",
    )
    .unwrap();
    assert!(skill_file(&patched).contains("Step two."));

    let ev = events(&e.core, s.id).unwrap();
    assert_eq!(
        ev.iter().map(|x| x.action.as_str()).collect::<Vec<_>>(),
        ["patched", "created"]
    );
    assert_eq!(
        (ev[0].actor.as_str(), ev[0].files.clone()),
        ("bot", vec!["SKILL.md".to_string()])
    );
    assert!(ev[0].revertable && !ev[0].changed_since);
    // The old text sits outside the skill directory.
    let saved = versions_dir(&e.data)
        .join(s.id.to_string())
        .join(ev[0].id.to_string())
        .join("SKILL.md");
    assert_eq!(std::fs::read_to_string(saved).unwrap(), first);

    let back = revert(&e.core, ev[0].id, false).unwrap();
    assert_eq!(skill_file(&back), first);
    let ev = events(&e.core, s.id).unwrap();
    assert_eq!(ev[0].action, "reverted");
    assert_eq!(ev[0].actor, "user");
    // The undo is saved too, so it can be undone.
    revert(&e.core, ev[0].id, false).unwrap();
    assert!(skill_file(&e.row("g", Kind::Shared)).contains("Step two."));
}

#[test]
fn undoing_is_allowed_on_a_locked_skill_and_asks_after_a_later_change() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Step one.",
        None,
    )
    .unwrap();
    patch(&e.core, Actor::User, &s, None, "Step one.", "Step two.").unwrap();
    // Someone edits the file by hand after the write.
    let path = Path::new(&s.dir).join(SKILL_FILE);
    let by_hand = std::fs::read_to_string(&path)
        .unwrap()
        .replace("Step two.", "Step 2, by hand.");
    std::fs::write(&path, &by_hand).unwrap();
    e.lock(s.id);
    let id = events(&e.core, s.id).unwrap()[0].id;
    assert!(events(&e.core, s.id).unwrap()[0].changed_since);
    let err = revert(&e.core, id, false).unwrap_err().to_string();
    assert!(err.contains("confirmation"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), by_hand);
    // Confirmed: undone, and the hand edit is kept as a version.
    revert(&e.core, id, true).unwrap();
    assert!(skill_file(&e.row("g", Kind::Shared)).contains("Step one."));
    let last = events(&e.core, s.id).unwrap()[0].id;
    revert(&e.core, last, true).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), by_hand);
}

#[test]
fn supporting_files_come_back_and_created_ones_go_away() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Text",
        None,
    )
    .unwrap();
    write_file(&e.core, Actor::User, &s, "references/a.md", "A\n").unwrap();
    write_file(&e.core, Actor::User, &s, "references/a.md", "B\n").unwrap();
    remove_file(&e.core, Actor::User, &s, "references/a.md").unwrap();
    let file = Path::new(&s.dir).join("references/a.md");
    let ids: Vec<i64> = events(&e.core, s.id)
        .unwrap()
        .iter()
        .map(|x| x.id)
        .collect();
    // newest first: removed, rewritten, written, created
    revert(&e.core, ids[0], false).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "B\n");
    revert(&e.core, ids[1], false).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "A\n");
    // A file the write made is removed again.
    revert(&e.core, ids[2], false).unwrap();
    assert!(!file.exists());
    // Undoing the creation takes the skill out of the global directory, keeping it aside.
    revert(&e.core, ids[3], false).unwrap();
    assert!(!Path::new(&s.dir).exists());
    assert!(
        stash_dir_for_test(&e, s.id)
            .join("g")
            .join(SKILL_FILE)
            .is_file()
    );
    assert!(
        find(
            &e.core,
            View {
                bot: None,
                project: None,
                ..Default::default()
            },
            "g"
        )
        .is_err(),
        "a skill that was taken out is not found"
    );
}

fn stash_dir_for_test(e: &Env, id: i64) -> PathBuf {
    e.data.join("skills-stash").join(id.to_string())
}

#[test]
fn only_the_newest_versions_and_the_first_are_kept() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "v0",
        None,
    )
    .unwrap();
    for i in 0..14 {
        patch(
            &e.core,
            Actor::User,
            &s,
            None,
            &format!("v{i}"),
            &format!("v{}", i + 1),
        )
        .unwrap();
    }
    let ev = events(&e.core, s.id).unwrap();
    assert_eq!(ev.len(), 15);
    let kept: Vec<bool> = ev.iter().map(|x| x.revertable).collect();
    assert!(kept[..10].iter().all(|k| *k), "the newest ten");
    assert!(kept[10..14].iter().all(|k| !*k), "older ones are dropped");
    assert!(kept[14], "the first, the skill as made, stays");
    let id = ev[11].id;
    assert!(
        revert(&e.core, id, true)
            .unwrap_err()
            .to_string()
            .contains("no longer kept")
    );
}

#[test]
fn a_write_that_cannot_save_the_old_text_is_refused_and_outside_edits_are_noted() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Text",
        None,
    )
    .unwrap();
    // The versions location is a file, so nothing can be saved under it.
    std::fs::remove_dir_all(versions_dir(&e.data)).unwrap();
    std::fs::write(versions_dir(&e.data), "block").unwrap();
    let err = patch(&e.core, Actor::User, &s, None, "Text", "Other")
        .unwrap_err()
        .to_string();
    assert!(err.contains("nothing was written"), "{err}");
    assert!(skill_file(&s).contains("Text"));
    assert_eq!(
        events(&e.core, s.id).unwrap().len(),
        1,
        "no history line for a write that did not happen"
    );
    std::fs::remove_file(versions_dir(&e.data)).unwrap();

    // A change by hand since the last scan is noted before the write works on the new text.
    let path = Path::new(&s.dir).join(SKILL_FILE);
    std::fs::write(&path, skill_file(&s).replace("Text", "Text by hand")).unwrap();
    patch(
        &e.core,
        Actor::User,
        &s,
        None,
        "by hand",
        "by hand, then bot",
    )
    .unwrap();
    let actions: Vec<String> = events(&e.core, s.id)
        .unwrap()
        .into_iter()
        .map(|x| x.action)
        .collect();
    assert_eq!(actions, ["patched", "external_changed", "created"]);
}

#[test]
fn moving_to_the_global_directory_is_in_the_history() {
    let e = env();
    let a = new_bot(&e, "A");
    let s = create(
        &e.core,
        Target::Bot(a.id),
        Actor::Bot(a.id),
        "mine",
        "Mine",
        "Text",
        None,
    )
    .unwrap();
    move_to_shared(&e.core, s.id).unwrap();
    let ev = events(&e.core, s.id).unwrap();
    assert_eq!(ev[0].action, "promoted");
    assert!(
        revert(&e.core, ev[0].id, true).is_err(),
        "a move is not a file write to undo"
    );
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
    let p = crate::prefix::for_bot(&e.core, &a).unwrap();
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
    assert_eq!(
        crate::prefix::for_bot(&e.core, &a).unwrap(),
        p,
        "prefix untouched"
    );

    crate::thread::bump_epoch(&e.core, a.thread_id).unwrap();
    let p = crate::prefix::for_bot(&e.core, &a).unwrap();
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

// ----- SK-U2: the history screen, undoing moves and groups, archiving and deleting for good -----

fn set_event(e: &Env, id: i64, sql: &str) {
    e.core
        .db
        .with(|c| {
            Ok(c.execute(
                &format!("UPDATE skill_events SET {sql} WHERE id = ?1"),
                [id],
            )?)
        })
        .unwrap();
}

#[test]
fn undoing_a_creation_archives_it_and_it_comes_back_or_goes_for_good() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Text",
        None,
    )
    .unwrap();
    let created = events(&e.core, s.id).unwrap()[0].id;
    let out = revert(&e.core, created, false).unwrap();
    assert_eq!(
        (out.state.as_str(), out.archive_reason.as_deref()),
        ("archived", Some("user"))
    );
    assert_eq!(out.origin_dir.as_deref(), Some(s.dir.as_str()));
    let kept = PathBuf::from(out.stash_dir.clone().unwrap());
    assert!(kept.join(SKILL_FILE).is_file() && !Path::new(&s.dir).exists());
    // A rescan leaves the archived row as it is.
    e.sync();
    assert_eq!(e.row("g", Kind::Shared).state, "archived");

    // The line that took it out is undone by bringing it back.
    let ev = events(&e.core, s.id).unwrap();
    assert_eq!(ev[0].action, "reverted");
    assert!(ev[0].revertable && ev[0].kept_in.is_some());
    let back = revert(&e.core, ev[0].id, false).unwrap();
    assert_eq!(back.state, "active");
    assert!(Path::new(&s.dir).join(SKILL_FILE).is_file() && !kept.exists());
    assert_eq!(events(&e.core, s.id).unwrap()[0].action, "restored");

    // Archived again, then something else takes its place: it is not brought back over that.
    let out = stash(&e.core, &back, "unused", "archived", &Origin::user(), "x").unwrap();
    write_skill(&shared_dir(&e.data), "g", &skill_text("g", "by hand"));
    let err = crate::skills_curate::restore(&e.core, out.id)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already exists"), "{err}");

    // Deleted for good: the kept files, the versions and the row.
    purge(&e.core, out.id).unwrap();
    assert!(!PathBuf::from(out.stash_dir.unwrap()).exists());
    assert!(!versions_dir(&e.data).join(s.id.to_string()).exists());
    assert!(e.core.db.with(|c| get(c, out.id)).unwrap().is_none());
    // The skill put there by hand is seen now; only an archived skill can be deleted for good.
    e.sync();
    let other = e.row("g", Kind::Shared);
    assert!(other.description.contains("by hand"));
    assert!(purge(&e.core, other.id).is_err());
}

#[test]
fn the_history_shows_every_skill_with_unread_marks_and_diffs() {
    let e = env();
    let a = new_bot(&e, "A");
    let s = create(
        &e.core,
        Target::Shared,
        Actor::Bot(a.id),
        "g",
        "Global",
        "Step one.\n",
        None,
    )
    .unwrap();
    patch(
        &e.core,
        Actor::Bot(a.id),
        &s,
        None,
        "Step one.",
        "Step two.",
    )
    .unwrap();
    let t = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "h",
        "Other",
        "Text",
        None,
    )
    .unwrap();
    let all = feed(&e.core, None, FEED_LIMIT).unwrap();
    assert_eq!(
        all.iter()
            .map(|x| (x.name.as_str(), x.action.as_str()))
            .collect::<Vec<_>>(),
        [("h", "created"), ("g", "patched"), ("g", "created")]
    );
    // What the user did is seen already; what the bot did waits to be opened.
    assert_eq!(
        all.iter().map(|x| x.unread).collect::<Vec<_>>(),
        [false, true, true]
    );
    assert_eq!(all[1].kind, Kind::Shared);
    open_event(&e.core, all[1].id).unwrap();
    assert!(!feed(&e.core, None, FEED_LIMIT).unwrap()[1].unread);

    let d = diff(&e.core, all[1].id).unwrap();
    assert_eq!(d.len(), 1);
    let change = d[0].change.clone().unwrap();
    assert!(
        change.contains("-Step one.") && change.contains("+Step two."),
        "{change}"
    );
    assert!(d[0].since.is_none());
    // Changed by hand afterwards: the diff from what the change left to now comes with it.
    let path = Path::new(&s.dir).join(SKILL_FILE);
    std::fs::write(&path, skill_file(&s).replace("Step two.", "Step 2.")).unwrap();
    let d = diff(&e.core, all[1].id).unwrap();
    assert!(d[0].change.as_deref().unwrap().contains("+Step two."));
    assert!(d[0].since.as_deref().unwrap().contains("+Step 2."));
    // The creation's diff is the whole file, taken from the next saved version.
    let d = diff(&e.core, all[2].id).unwrap();
    assert!(d[0].change.as_deref().unwrap().contains("+Step one."));
    let _ = t;
}

#[test]
fn a_rename_and_a_curator_round_are_undone_together() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "old",
        "Old",
        "Uses old.",
        None,
    )
    .unwrap();
    let u = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "user",
        "User",
        "See old.",
        None,
    )
    .unwrap();
    // A rename as the review would do it (7.8): directory moved, name changed, a reference rewritten.
    let new_dir = shared_dir(&e.data).join("new");
    std::fs::rename(&s.dir, &new_dir).unwrap();
    e.core
        .db
        .with(|c| {
            Ok(c.execute(
                "UPDATE skills SET dir = ?2 WHERE id = ?1",
                params![s.id, dir_str(&new_dir)],
            )?)
        })
        .unwrap();
    let group = Origin {
        actor: "review",
        task_id: None,
        group_id: Some("rename-1".into()),
        moved_from: None,
    };
    let renamed = Skill {
        dir: dir_str(&new_dir),
        ..s.clone()
    };
    let text = skill_file(&renamed).replace("name: old", "name: new");
    history::apply(
        &e.core,
        &renamed,
        &Origin {
            moved_from: Some(s.dir.clone()),
            ..group.clone()
        },
        "renamed",
        SKILL_FILE,
        &new_dir.join(SKILL_FILE),
        Some(&text),
        "renamed old to new",
    )
    .unwrap();
    history::apply(
        &e.core,
        &u,
        &group,
        "patched",
        SKILL_FILE,
        &Path::new(&u.dir).join(SKILL_FILE),
        Some(&skill_file(&u).replace("See old.", "See new.")),
        "reference",
    )
    .unwrap();
    e.sync();
    assert_eq!(e.row("new", Kind::Shared).id, s.id);

    // Undoing the rename line undoes the whole group.
    let line = events(&e.core, s.id).unwrap()[0].clone();
    assert_eq!((line.action.as_str(), line.revertable), ("renamed", true));
    revert(&e.core, line.id, false).unwrap();
    let back = e.row("old", Kind::Shared);
    assert_eq!((back.id, back.dir.as_str()), (s.id, s.dir.as_str()));
    assert!(skill_file(&back).contains("name: old") && !new_dir.exists());
    assert!(skill_file(&e.row("user", Kind::Shared)).contains("See old."));
    // The undo is a rename back, so it can be undone in turn.
    let undo = events(&e.core, s.id).unwrap()[0].clone();
    assert_eq!(undo.action, "renamed");
    revert(&e.core, undo.id, false).unwrap();
    assert_eq!(e.row("new", Kind::Shared).id, s.id);

    // A curator round: one skill archived and one patched under one group, put back at once.
    let target = e.row("user", Kind::Shared);
    let round = Origin {
        actor: "curator",
        task_id: None,
        group_id: Some("curator-1".into()),
        moved_from: None,
    };
    let gone = stash(
        &e.core,
        &e.row("new", Kind::Shared),
        "merged",
        "merged",
        &round,
        "merged into user",
    )
    .unwrap();
    history::apply(
        &e.core,
        &target,
        &round,
        "patched",
        SKILL_FILE,
        &Path::new(&target.dir).join(SKILL_FILE),
        Some(&skill_file(&target).replace("See new.", "See new; merged.")),
        "merged in",
    )
    .unwrap();
    e.sync();
    let lines = feed(&e.core, None, FEED_LIMIT).unwrap();
    assert!(
        lines
            .iter()
            .filter(|l| l.group_id.as_deref() == Some("curator-1"))
            .all(|l| l.revertable && l.unread)
    );
    revert_group(&e.core, "curator-1", false).unwrap();
    assert_eq!(
        e.core.db.with(|c| get(c, gone.id)).unwrap().unwrap().state,
        "active"
    );
    assert!(!skill_file(&e.row("user", Kind::Shared)).contains("merged."));
}

#[test]
fn an_external_skill_is_undone_in_place_and_soon_archived_lines_are_not_changes() {
    let e = env();
    let ext = e.data.join("ext");
    e.core
        .db
        .set_setting(EXTERNAL_DIRS_KEY, &vec![dir_str(&ext)])
        .unwrap();
    write_skill(&ext, "x", &skill_text("x", "External"));
    sync(&e.core).unwrap();
    let x = e.row("x", Kind::External);
    history::apply(
        &e.core,
        &x,
        &Origin {
            actor: "review",
            task_id: None,
            group_id: None,
            moved_from: None,
        },
        "patched",
        SKILL_FILE,
        &Path::new(&x.dir).join(SKILL_FILE),
        Some(&skill_text("x", "External").replace("Body.", "Better.")),
        "fixed",
    )
    .unwrap();
    let stale = record(
        &e.core,
        &x,
        "stale",
        &Origin {
            actor: "curator",
            ..Origin::user()
        },
        "soon",
    )
    .unwrap();
    let lines = events(&e.core, x.id).unwrap();
    assert_eq!(lines[0].id, stale);
    assert!(!lines[0].revertable && lines[0].unread);
    assert!(revert(&e.core, stale, true).is_err());
    assert!(lines[1].revertable);
    revert(&e.core, lines[1].id, false).unwrap();
    assert!(skill_file(&x).contains("Body."));
    // External skills are never kept aside.
    assert!(stash(&e.core, &x, "unused", "archived", &Origin::user(), "").is_err());
    set_event(&e, stale, "opened_at = 1");
    assert!(!events(&e.core, x.id).unwrap()[0].unread);
}

#[test]
fn review_numbers_say_when_there_is_nothing_to_report_and_projects_have_a_switch() {
    let e = env();
    let s = review_stats(&e.core, 30).unwrap();
    assert_eq!((s.reviews, s.cost_usd), (None, None));
    let task = review(&e, new_bot(&e, "A").id).task().unwrap();
    e.core
        .db
        .with(|c| {
            c.execute_batch(&format!(
                "INSERT INTO requests(ts, thread_id, thread_kind, provider, model, api, stop_reason, duration_ms,
                   input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_input, cost_output,
                   cost_cache_read, cost_cache_write, cost_total, cost_no_cache, context_window)
                 VALUES ({0}, 7, 'skill', 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0.25, 0.25, 1),
                        ({0}, 7, 'skill', 'p', 'm', 'a', 'stop', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0.5, 0.5, 1);
                 INSERT INTO skill_reviews(ts, task_id, tool_calls, method, result) VALUES ({0}, {1}, 9, 'fork', 'done');
                 INSERT INTO projects(id, name, path, default_branch, created_at) VALUES (1, 'web', '/r/web', 'main', 0);",
                now_ms(),
                task
            ))?;
            Ok(())
        })
        .unwrap();
    let s = review_stats(&e.core, 30).unwrap();
    assert_eq!((s.reviews, s.cost_usd), (Some(1), Some(0.75)));
    assert!(
        project_switches(&e.core).unwrap()[0].repo_autofix,
        "on by default"
    );
    set_repo_autofix(&e.core, 1, false).unwrap();
    assert!(!e.core.db.with(|c| repo_autofix(c, 1)).unwrap());
}

// ---------------------------------------------------------------------------------------------------------------
// Managed skills and the 4.3 / 6.7 checks (SK-M1).

/// The review of a task of `bot` (a task row, so the history can point at it): task id 700 + bot id.
fn review(e: &Env, bot: i64) -> Actor {
    let task = 700 + bot;
    e.core
        .db
        .with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO threads(id, kind, bot_id, created_at) VALUES (?1, 'task', ?2, 0)",
                [task, bot],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO tasks(id, bot_id, thread_id, title, model, status, created_at, updated_at)
                 VALUES (?1, ?2, ?1, 't', 'test/m', 'done', 0, 0)",
                [task, bot],
            )?;
            Ok(())
        })
        .unwrap();
    Actor::Review {
        bot,
        task,
        project: None,
    }
}

#[test]
fn the_review_makes_managed_skills_and_nobody_else_does() {
    let e = env();
    let a = new_bot(&e, "A");
    let target = Target::managed_for(a.id, None);
    let s = create(
        &e.core,
        target,
        review(&e, a.id),
        "flaky-tests",
        "Chasing flaky tests: rerun, isolate, fix the order",
        "Steps.",
        None,
    )
    .unwrap();
    assert_eq!((s.kind, s.scope()), (Kind::Managed, Scope::Bot(a.id)));
    assert!(
        managed_dir(&e.data)
            .join(format!("bot-{}/flaky-tests/SKILL.md", a.id))
            .is_file()
    );
    // The task it came from, on the row and on the history line.
    assert_eq!(s.created_task, Some(700 + a.id));
    let task: Option<i64> = e
        .core
        .db
        .with(|c| {
            Ok(c.query_row(
                "SELECT task_id FROM skill_events WHERE skill_id = ?1",
                [s.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(task, Some(700 + a.id));
    assert_eq!(events(&e.core, s.id).unwrap()[0].actor, "review");
    assert!(read(&e.core, view(a.id), None, "flaky-tests", None).is_ok());

    for actor in [Actor::User, Actor::Bot(a.id)] {
        assert!(create(&e.core, target, actor, "x", "d", "b", None).is_err());
    }
    assert!(
        create(
            &e.core,
            Target::Shared,
            review(&e, a.id),
            "x",
            "d",
            "b",
            None
        )
        .is_err()
    );
    let long = "d".repeat(MANAGED_DESCRIPTION_MAX_CHARS + 1);
    assert!(create(&e.core, target, review(&e, a.id), "x", &long, "b", None).is_err());
    // Another bot's review does not see (and so does not change) it.
    let b = new_bot(&e, "B");
    assert!(patch(&e.core, review(&e, b.id), &s, None, "Steps.", "x").is_err());
    assert!(patch(&e.core, review(&e, a.id), &s, None, "Steps.", "More steps.").is_ok());
}

#[test]
fn a_new_skill_like_a_managed_one_is_refused_unless_told_apart() {
    let e = env();
    let a = new_bot(&e, "A");
    let target = Target::managed_for(a.id, None);
    create(
        &e.core,
        target,
        review(&e, a.id),
        "rust-test-run",
        "Run the Rust tests of the workspace",
        "b",
        None,
    )
    .unwrap();
    let err = create(
        &e.core,
        target,
        review(&e, a.id),
        "rust-tests-run",
        "Run the Rust tests of a workspace",
        "b",
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("`rust-test-run`"), "{err}");
    let s = create(
        &e.core,
        target,
        review(&e, a.id),
        "rust-tests-run",
        "Run the Rust tests of a workspace",
        "b",
        Some("rust-test-run is for cargo; this is for nextest"),
    )
    .unwrap();
    assert!(
        events(&e.core, s.id).unwrap()[0]
            .summary
            .contains("nextest")
    );
    // The user is not held to it.
    create(
        &e.core,
        Target::Shared,
        Actor::User,
        "rust-test-runs",
        "Run the Rust tests of the workspace",
        "b",
        None,
    )
    .unwrap();
    // A name the user's skill has.
    let err = create(
        &e.core,
        target,
        review(&e, a.id),
        "rust-test-runs",
        "Other",
        "b",
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("user's shared skill"), "{err}");
    // Japanese descriptions overlap by pairs of characters.
    create(
        &e.core,
        target,
        review(&e, a.id),
        "ja-doc",
        "日本語の技術文書を書くときの決まり",
        "b",
        None,
    )
    .unwrap();
    assert!(
        create(
            &e.core,
            target,
            review(&e, a.id),
            "ja-docs",
            "日本語の技術文書を書くときの決まり事",
            "b",
            None
        )
        .is_err()
    );
}

#[test]
fn secrets_and_hard_links_are_not_written() {
    let e = env();
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Text",
        None,
    )
    .unwrap();
    let key = format!("sk-ant-{}", "a1".repeat(20));
    assert!(create(&e.core, Target::Shared, Actor::User, "h", "d", &key, None).is_err());
    assert!(patch(&e.core, Actor::User, &s, None, "Text", &key).is_err());
    assert!(
        write_file(
            &e.core,
            Actor::User,
            &s,
            "references/k.md",
            "-----BEGIN RSA PRIVATE KEY-----"
        )
        .is_err()
    );
    let file = Path::new(&s.dir).join(SKILL_FILE);
    std::fs::hard_link(&file, e.home.join("elsewhere.md")).unwrap();
    let err = patch(&e.core, Actor::User, &s, None, "Text", "Other").unwrap_err();
    assert!(err.to_string().contains("link"), "{err}");
    // The temporary file of a write is a dot file, so a scan never lists it.
    std::fs::remove_file(e.home.join("elsewhere.md")).unwrap();
    patch(&e.core, Actor::User, &s, None, "Text", "Other").unwrap();
    assert!(
        std::fs::read_dir(&s.dir)
            .unwrap()
            .flatten()
            .all(|f| f.file_name() == SKILL_FILE)
    );
}

#[test]
fn a_managed_skill_made_mine_is_global_and_locked_and_its_creation_undoes_to_the_archive() {
    let e = env();
    let a = new_bot(&e, "A");
    let target = Target::managed_for(a.id, None);
    let s = create(&e.core, target, review(&e, a.id), "kept", "Kept", "b", None).unwrap();
    let moved = move_to_shared(&e.core, s.id).unwrap();
    assert_eq!((moved.kind, moved.locked), (Kind::Shared, true));
    assert!(patch(&e.core, review(&e, a.id), &moved, None, "b", "c").is_err());

    let t = create(&e.core, target, review(&e, a.id), "gone", "Gone", "b", None).unwrap();
    let created = events(&e.core, t.id).unwrap()[0].id;
    revert(&e.core, created, false).unwrap();
    assert!(
        managed_dir(&e.data)
            .join(format!(".archive/bot-{}/gone/SKILL.md", a.id))
            .is_file()
    );
    assert!(read(&e.core, view(a.id), None, "gone", None).is_err());
}

#[test]
fn the_users_switches_pin_and_lock() {
    let e = env();
    let a = new_bot(&e, "A");
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "Text",
        None,
    )
    .unwrap();
    set_pinned(&e.core, s.id, true).unwrap();
    set_locked(&e.core, s.id, true).unwrap();
    let g = e.row("g", Kind::Shared);
    assert!(g.pinned && g.locked);
    assert!(patch(&e.core, Actor::Bot(a.id), &g, None, "Text", "x").is_err());
    set_locked(&e.core, s.id, false).unwrap();
    let g = e.row("g", Kind::Shared);
    assert!(patch(&e.core, Actor::Bot(a.id), &g, None, "Text", "x").is_ok());
    assert!(set_locked(&e.core, 9_999, true).is_err());
}

#[test]
fn external_directories_are_turned_on_and_off_and_rows_keep_their_lock() {
    let mut e = env();
    Arc::get_mut(&mut e.core).expect("fresh Core").home = Some(e.home.clone());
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

#[tokio::test]
async fn the_bot_reads_a_skill_before_it_changes_it() {
    use crate::agent::ToolCx;
    let e = env();
    let a = new_bot(&e, "A");
    create(
        &e.core,
        Target::Shared,
        Actor::User,
        "tip",
        "A tip",
        "Do it.",
        None,
    )
    .unwrap();
    let cx = ToolCx {
        thread_id: a.thread_id,
        cwd: e.data.clone(),
        cancel: Default::default(),
        spill_dir: None,
        web: None,
    };
    let manage = crate::tools::skill_manage_tool(&e.core, a.id);
    let patch =
        serde_json::json!({"action": "patch", "name": "tip", "old": "Do it.", "new": "Do that."});
    let out = manage.call(patch.clone(), &cx).await;
    assert!(out.is_error);
    crate::tools::skill_tool(&e.core, a.id, None)
        .call(serde_json::json!({"name": "tip"}), &cx)
        .await;
    assert!(!manage.call(patch, &cx).await.is_error);
}

#[test]
fn each_bots_list_size_is_counted() {
    let e = env();
    let a = new_bot(&e, "A");
    write_skill(&shared_dir(&e.data), "w", &skill_text("w", "Write"));
    sync(&e.core).unwrap();
    let sizes = list_sizes(&e.core).unwrap();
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
    e.core
        .db
        .with(|c| {
            Ok(c.execute(
                "INSERT OR IGNORE INTO projects(id, name, path, default_branch, created_at) VALUES (1, 'web', ?1, 'main', 0)",
                [dir_str(repo)],
            )?)
        })
        .unwrap();
    e.sync();
    e.row(name, Kind::Repo)
}

/// An external skill directory under the data directory (not the real home), read by the scan.
fn external(e: &Env, name: &str, text: &str) -> Skill {
    let ext = e.data.join("ext");
    e.core
        .db
        .set_setting(EXTERNAL_DIRS_KEY, &vec![dir_str(&ext)])
        .unwrap();
    write_skill(&ext, name, text);
    sync(&e.core).unwrap();
    e.row(name, Kind::External)
}

fn actions(e: &Env, id: i64) -> Vec<String> {
    events(&e.core, id)
        .unwrap()
        .into_iter()
        .map(|x| x.action)
        .collect()
}

/// 7.3: a bot and the review change the user's own skills (global, the bot's) and external ones; the lock, the
/// view, links and the frontmatter check hold for all of them.
#[test]
fn the_users_and_external_skills_are_changed_and_locked_ones_and_links_are_not() {
    let e = env();
    let (a, b) = (new_bot(&e, "A"), new_bot(&e, "B"));
    let global = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "g",
        "Global",
        "One.",
        None,
    )
    .unwrap();
    let own = create(
        &e.core,
        Target::Bot(a.id),
        Actor::User,
        "own",
        "Own",
        "One.",
        None,
    )
    .unwrap();
    let ext = external(&e, "x", &skill_text("x", "External"));

    for (n, actor) in [Actor::Bot(a.id), review(&e, a.id)].into_iter().enumerate() {
        let (was, now) = (["One.", "Two."][n], ["Two.", "Three."][n]);
        assert_eq!(
            patch(&e.core, actor, &global, None, was, now)
                .unwrap()
                .patch_count,
            n as i64 + 1
        );
        patch(&e.core, actor, &own, None, was, now).unwrap();
        let (was, now) = (["Body.", "Body two."][n], ["Body two.", "Body three."][n]);
        patch(&e.core, actor, &ext, None, was, now).unwrap();
        write_file(&e.core, actor, &ext, "references/more.md", "More.").unwrap();
    }
    assert!(skill_file(&global).contains("Three.") && skill_file(&own).contains("Three."));
    assert!(skill_file(&ext).contains("Body three."));
    assert!(Path::new(&ext.dir).join("references/more.md").is_file());
    // In the history as the review's, with its task, and undone in place.
    let line = events(&e.core, ext.id).unwrap()[1].clone();
    assert_eq!(
        (line.actor.as_str(), line.task_id),
        ("review", Some(700 + a.id))
    );
    assert!(line.revertable && line.unread);
    // The external file has no temporary file left beside it.
    let left: Vec<_> = std::fs::read_dir(&ext.dir)
        .unwrap()
        .flatten()
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(left.iter().all(|n| !n.starts_with('.')), "{left:?}");

    // Another bot's review sees neither A's own skill nor may change it; the global and external ones it may.
    assert!(patch(&e.core, review(&e, b.id), &own, None, "Three.", "x").is_err());
    assert!(patch(&e.core, review(&e, b.id), &global, None, "Three.", "Four.").is_ok());

    // 4.3 rule 10: the name is changed by `rename` only, and the description stays.
    let err = patch(&e.core, review(&e, a.id), &ext, None, "name: x", "name: y").unwrap_err();
    assert!(err.to_string().contains("`rename`"), "{err}");
    assert!(
        patch(
            &e.core,
            review(&e, a.id),
            &ext,
            None,
            "description: External",
            "description:"
        )
        .is_err()
    );
    assert!(patch(&e.core, review(&e, a.id), &ext, None, "---\nname", "name").is_err());
    let key = format!("sk-ant-{}", "a1".repeat(20));
    assert!(patch(&e.core, review(&e, a.id), &ext, None, "Body three.", &key).is_err());

    // Locked: nothing is written by a bot or the review, whatever the action; the user still writes.
    for s in [&global, &own, &ext] {
        e.lock(s.id);
    }
    for s in [&global, &own, &ext] {
        let s = e.core.db.with(|c| get(c, s.id)).unwrap().unwrap();
        let before = skill_file(&s);
        for actor in [Actor::Bot(a.id), review(&e, a.id)] {
            let err = patch(&e.core, actor, &s, None, "---", "x").unwrap_err();
            assert!(err.to_string().contains("locked"), "{err}");
            assert!(write_file(&e.core, actor, &s, "references/a.md", "x").is_err());
            assert!(rename(&e.core, actor, &s, "other-name").is_err());
        }
        assert_eq!(skill_file(&s), before);
    }
    let x = e.row("x", Kind::External);
    assert!(remove_file(&e.core, Actor::Bot(a.id), &x, "references/more.md").is_err());
    assert!(remove_file(&e.core, Actor::User, &x, "references/more.md").is_ok());

    // A linked external skill (directory or file) is never written.
    let real = e.data.join("elsewhere/linked");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join(SKILL_FILE), skill_text("linked", "Linked")).unwrap();
    std::os::unix::fs::symlink(&real, e.data.join("ext/linked")).unwrap();
    write_skill(&e.data.join("ext"), "filelink", "x");
    std::fs::remove_file(e.data.join("ext/filelink").join(SKILL_FILE)).unwrap();
    std::fs::write(
        e.data.join("elsewhere/f.md"),
        skill_text("filelink", "File link"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        e.data.join("elsewhere/f.md"),
        e.data.join("ext/filelink").join(SKILL_FILE),
    )
    .unwrap();
    sync(&e.core).unwrap();
    for name in ["linked", "filelink"] {
        let s = e.row(name, Kind::External);
        for actor in [Actor::User, Actor::Bot(a.id), review(&e, a.id)] {
            let err = patch(&e.core, actor, &s, None, "Body.", "x").unwrap_err();
            assert!(err.to_string().contains("link"), "{err}");
            assert!(rename(&e.core, actor, &s, "moved").is_err());
        }
    }
    assert!(
        std::fs::read_to_string(real.join(SKILL_FILE))
            .unwrap()
            .contains("Body.")
    );
}

/// 7.6: a file changed outside since it was last seen is noted (`external_changed`, once), the write works on
/// what is there now, and a change that lands between the read and the rename is never overwritten.
#[test]
fn an_outside_change_is_noted_and_never_overwritten() {
    use std::os::unix::fs::PermissionsExt;
    let e = env();
    let a = new_bot(&e, "A");
    let x = external(&e, "x", &skill_text("x", "External"));
    let path = Path::new(&x.dir).join(SKILL_FILE);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

    // Claude Code (or an editor) rewrites the file; the row still has the old hash.
    std::fs::write(
        &path,
        skill_file(&x).replace("Body.", "Body, edited outside."),
    )
    .unwrap();
    // The text the writer remembers is gone: refused, nothing written.
    assert!(patch(&e.core, Actor::Bot(a.id), &x, None, "Body.\n", "Mine.\n").is_err());
    patch(
        &e.core,
        Actor::Bot(a.id),
        &x,
        None,
        "edited outside",
        "edited outside, then here",
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("Body, edited outside, then here."), "{text}");
    assert_eq!(
        actions(&e, x.id),
        ["patched", "external_changed"],
        "noted once"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    // The saved version is the outside one, so undoing goes back to it and not to something older.
    let line = events(&e.core, x.id).unwrap()[0].clone();
    revert(&e.core, line.id, false).unwrap();
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("Body, edited outside.")
    );

    // Between the temporary file and the rename the file changes once: the write is worked out again from it.
    let hits = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = hits.clone();
    write::BEFORE_RENAME.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |p: &Path| {
            if p.ends_with(SKILL_FILE) {
                seen.set(seen.get() + 1);
                if seen.get() == 1 {
                    let now = std::fs::read_to_string(p).unwrap();
                    std::fs::write(p, now.replace("# x", "# x (raced)")).unwrap();
                }
            }
        }));
    });
    let before = actions(&e, x.id).len();
    patch(
        &e.core,
        Actor::Bot(a.id),
        &x,
        None,
        "edited outside",
        "kept",
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# x (raced)") && text.contains("Body, kept."),
        "{text}"
    );
    assert_eq!(hits.get(), 2);
    assert_eq!(
        actions(&e, x.id)[..actions(&e, x.id).len() - before],
        ["patched", "external_changed"],
        "the write that lost the race left no line"
    );

    // It keeps changing: after the one retry the write gives up and the outside text stays.
    let n = std::rc::Rc::new(std::cell::Cell::new(0));
    let m = n.clone();
    write::BEFORE_RENAME.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |p: &Path| {
            m.set(m.get() + 1);
            let now = std::fs::read_to_string(p).unwrap();
            std::fs::write(p, format!("{now}outside {}\n", m.get())).unwrap();
        }));
    });
    let lines = actions(&e, x.id).len();
    let err = patch(&e.core, Actor::Bot(a.id), &x, None, "kept", "lost").unwrap_err();
    write::BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
    assert!(err.to_string().contains("changed by someone else"), "{err}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("outside 2") && text.contains("kept") && !text.contains("lost"),
        "{text}"
    );
    assert_eq!(n.get(), 2, "one retry");
    // Only the note that it changed outside was added; no write.
    assert_eq!(
        actions(&e, x.id)[..actions(&e, x.id).len() - lines],
        ["external_changed"]
    );
    assert!(!Path::new(&x.dir).join(".SKILL.md.tmp").exists());
}

/// A task of project 1 in a worktree (a directory git would call one) that holds a copy of the repository's
/// skills. Returns the review of that task and the worktree.
fn task_in_worktree(e: &Env, bot: i64, repo: &Path) -> (Actor, PathBuf) {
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
    let Actor::Review { task, .. } = review(e, bot) else {
        unreachable!()
    };
    e.core
        .db
        .with(|c| {
            Ok(c.execute(
                "UPDATE tasks SET project_id = 1, isolation = 'worktree', worktree = ?2 WHERE id = ?1",
                params![task, dir_str(&tree)],
            )?)
        })
        .unwrap();
    let actor = Actor::Review {
        bot,
        task,
        project: Some(1),
    };
    (actor, tree)
}

/// 4.2: a task that works in a worktree reads its repository's skills from that worktree; another conversation
/// reads the main checkout.
#[test]
fn a_task_reads_its_repositorys_skills_from_its_worktree() {
    let e = env();
    let a = new_bot(&e, "A");
    let repo = e.data.join("repo");
    let r = repo_skill(&e, &repo, "r");
    let (actor, tree) = task_in_worktree(&e, a.id, &repo);
    let task = actor.task().unwrap();
    std::fs::write(
        tree.join(".claude/skills/r").join(SKILL_FILE),
        skill_file(&r).replace("Body.", "Body of the branch."),
    )
    .unwrap();
    let view = View {
        bot: Some(a.id),
        project: Some(1),
        ..Default::default()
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

/// 7.7: nothing is written into a repository. The review's first change to a repository's skill makes the
/// project's copy of it and changes that; the project's tasks read the copy from then on, other projects and
/// the main bot do not see it, and putting the copy away brings the repository's skill back.
#[test]
fn the_review_changes_the_projects_copy_of_a_repository_skill() {
    let e = env();
    let a = new_bot(&e, "A");
    let repo = e.data.join("repo");
    let r = repo_skill(&e, &repo, "r");
    std::fs::create_dir_all(repo.join(".claude/skills/r/references")).unwrap();
    std::fs::write(repo.join(".claude/skills/r/references/how.md"), "How.").unwrap();
    let main = skill_file(&r);
    let Actor::Review { task, .. } = review(&e, a.id) else {
        unreachable!()
    };
    let actor = Actor::Review {
        bot: a.id,
        task,
        project: Some(1),
    };
    let view = View {
        bot: Some(a.id),
        project: Some(1),
        ..Default::default()
    };
    let untouched = |e: &Env| {
        assert_eq!(skill_file(&r), main);
        assert!(!e.rows().iter().any(|s| s.kind == Kind::Managed));
    };

    // The user and a bot do not change it, a review of another project does not see it.
    assert!(patch(&e.core, Actor::User, &r, None, "Body.", "x").is_err());
    assert!(patch(&e.core, Actor::Bot(a.id), &r, None, "Body.", "x").is_err());
    let elsewhere = Actor::Review {
        bot: a.id,
        task,
        project: None,
    };
    assert!(patch(&e.core, elsewhere, &r, None, "Body.", "x").is_err());
    // The project's switch is off: read only.
    set_repo_autofix(&e.core, 1, false).unwrap();
    let err = patch(&e.core, actor, &r, None, "Body.", "x").unwrap_err();
    assert!(err.to_string().contains("switched off"), "{err}");
    set_repo_autofix(&e.core, 1, true).unwrap();
    // Locked: no copy either.
    e.lock(r.id);
    let err = patch(&e.core, actor, &e.row("r", Kind::Repo), None, "Body.", "x").unwrap_err();
    assert!(err.to_string().contains("locked"), "{err}");
    e.core
        .db
        .with(|c| Ok(c.execute("UPDATE skills SET locked = 0", [])?))
        .unwrap();
    untouched(&e);

    // A change that is refused leaves no copy behind.
    assert!(patch(&e.core, actor, &r, None, "not there", "x").is_err());
    untouched(&e);
    assert!(!managed_dir(&e.data).join("project-1/r").exists());

    // The first change copies the skill, its other files too, and changes the copy.
    let copy = patch(&e.core, actor, &r, None, "Body.", "Body fixed.").unwrap();
    assert_eq!(
        (
            copy.kind,
            copy.scope(),
            copy.name.as_str(),
            copy.created_task
        ),
        (Kind::Managed, Scope::Project(1), "r", Some(task))
    );
    assert_eq!(copy.repo_hash.as_deref(), Some(r.hash.as_str()));
    assert!(Path::new(&copy.dir).starts_with(managed_dir(&e.data)));
    assert_eq!(skill_file(&copy), main.replace("Body.", "Body fixed."));
    assert_eq!(
        std::fs::read_to_string(Path::new(&copy.dir).join("references/how.md")).unwrap(),
        "How."
    );
    assert_eq!(skill_file(&r), main);
    assert_eq!(actions(&e, copy.id), ["patched", "created"]);
    assert!(actions(&e, r.id).is_empty());
    // A later change goes to the same copy, whichever row is named.
    write_file(&e.core, actor, &r, "references/more.md", "More.").unwrap();
    let copy = patch(
        &e.core,
        actor,
        &copy,
        None,
        "Body fixed.",
        "Body fixed twice.",
    )
    .unwrap();
    assert_eq!(
        e.rows().iter().filter(|s| s.kind == Kind::Managed).count(),
        1
    );
    assert!(!repo.join(".claude/skills/r/references/more.md").exists());

    // The project's tasks read the copy; the repository's own is hidden behind it, there only.
    let all = e.rows();
    let seen = resolve(&all, view);
    let of = |id: i64| seen.iter().find(|x| x.skill.id == id).unwrap().shadowed_by;
    assert_eq!((of(copy.id), of(r.id)), (None, Some(copy.id)));
    assert!(
        read(&e.core, view, None, "r", None)
            .unwrap()
            .contains("Body fixed twice.")
    );
    let main_bot = View {
        bot: Some(a.id),
        project: None,
        ..Default::default()
    };
    assert!(find(&e.core, main_bot, "r").is_err());
    let entry = |e: &Env, id: i64| {
        entries(e.rows())
            .into_iter()
            .find(|x| x.skill.id == id)
            .unwrap()
    };
    assert_eq!(entry(&e, r.id).shadowed_by, Some(copy.id));
    assert!(!entry(&e, copy.id).repo_changed);
    // The copy keeps its place over a rescan, and says so when the repository's skill changes after it.
    std::fs::write(
        Path::new(&r.dir).join(SKILL_FILE),
        main.replace("Body.", "Body, by hand."),
    )
    .unwrap();
    e.sync();
    assert!(entry(&e, copy.id).repo_changed);
    assert_eq!(find(&e.core, view, "r").unwrap().id, copy.id);

    // It stands in for the skill of its name: not renamed, not moved to the global directory.
    assert!(rename(&e.core, Actor::User, &copy, "s").is_err());
    assert!(move_to_shared(&e.core, copy.id).is_err());
    // Put away, the repository's skill is read again; only a copy is put away like this.
    assert!(drop_repo_copy(&e.core, r.id).is_err());
    let away = drop_repo_copy(&e.core, copy.id).unwrap();
    assert_eq!(away.state, "archived");
    assert_eq!(find(&e.core, view, "r").unwrap().id, r.id);
    assert!(
        read(&e.core, view, None, "r", None)
            .unwrap()
            .contains("Body, by hand.")
    );
    // The next change starts from the repository's skill as it is now.
    let again = patch(
        &e.core,
        actor,
        &e.row("r", Kind::Repo),
        None,
        "by hand",
        "anew",
    )
    .unwrap();
    assert_ne!(again.id, copy.id);
    assert!(skill_file(&again).contains("Body, anew."));
    // Undoing the copy's creation takes it out too.
    let made = events(&e.core, again.id).unwrap().pop().unwrap();
    assert_eq!(made.action, "created");
    revert(&e.core, made.id, true).unwrap();
    assert_eq!(find(&e.core, view, "r").unwrap().id, r.id);
}

fn alias_rows(e: &Env, id: i64) -> Vec<String> {
    e.core.db.with(|c| aliases_of(c, id)).unwrap()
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

/// 7.8: `rename` moves the directory, sets the frontmatter's name, keeps the row (lock, reads), leaves the old
/// name as an alias `skill` still finds, rewrites what other skills call it, and is undone as one group.
#[test]
fn a_rename_keeps_the_row_rewrites_references_and_leaves_the_old_name_behind() {
    let e = env();
    let a = new_bot(&e, "A");
    let bot = Actor::Bot(a.id);
    let s = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "old-way",
        "Old",
        "The old-way itself.",
        None,
    )
    .unwrap();
    read(&e.core, view(a.id), None, "old-way", None).unwrap();
    let user = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "user",
        "User",
        "See `old-way` and /old-way, not old-way-2.",
        None,
    )
    .unwrap();
    write_file(
        &e.core,
        Actor::User,
        &user,
        "references/more.md",
        "Then old-way again.",
    )
    .unwrap();
    let locked = create(
        &e.core,
        Target::Shared,
        Actor::User,
        "kept",
        "Kept",
        "Calls old-way.",
        None,
    )
    .unwrap();
    e.lock(locked.id);
    let other_bot = new_bot(&e, "B");
    let theirs = create(
        &e.core,
        Target::Bot(other_bot.id),
        Actor::User,
        "theirs",
        "Theirs",
        "Calls old-way.",
        None,
    )
    .unwrap();
    external(
        &e,
        "ext",
        &skill_text("ext", "External").replace("Body.", "Run old-way first."),
    );
    // A task that waits to start was told to read the skill.
    e.core
        .db
        .with(|c| {
            c.execute_batch(
                "INSERT INTO threads(id, kind, bot_id, created_at) VALUES (900, 'task', 1, 0);
                 INSERT INTO tasks(id, bot_id, thread_id, title, model, status, created_at, updated_at)
                   VALUES (900, 1, 900, 't', 'test/m', 'queued', 0, 0);",
            )?;
            Ok(())
        })
        .unwrap();
    let first = router::Message::User {
        content: vec![router::Content::Text {
            text: "Before you start, read these skills with `skill`: `old-way`, `user`.\n\nDo old-way things.".into(),
        }],
        timestamp: 0,
    };
    crate::thread::append_input(&e.core, 900, &first, "bot").unwrap();

    // Refused: a bad name, a name in use, the same name.
    for bad in ["Old Way", "user", "old-way", "../x"] {
        assert!(rename(&e.core, bot, &s, bad).is_err(), "{bad}");
    }
    let done = rename(&e.core, bot, &s, "new-way").unwrap();
    assert_eq!(
        (done.id, done.name.as_str(), done.read_count),
        (s.id, "new-way", 1)
    );
    assert_eq!(done.dir, dir_str(&shared_dir(&e.data).join("new-way")));
    assert!(!Path::new(&s.dir).exists());
    let text = skill_file(&done);
    assert!(
        text.contains("name: new-way\n") && text.contains("The old-way itself."),
        "{text}"
    );
    assert_eq!(done.hash, sha256_hex(text.as_bytes()));
    assert_eq!(
        e.rows()
            .iter()
            .filter(|r| r.name == "new-way" || r.name == "old-way")
            .count(),
        1
    );

    // References: the user's skill and its supporting file and the external skill follow; the locked one and
    // another bot's (which this bot does not see) stay and are named on the line.
    assert!(
        skill_file(&e.row("user", Kind::Shared))
            .contains("See `new-way` and /new-way, not old-way-2.")
    );
    assert_eq!(
        std::fs::read_to_string(Path::new(&user.dir).join("references/more.md")).unwrap(),
        "Then new-way again."
    );
    assert!(skill_file(&e.row("ext", Kind::External)).contains("Run new-way first."));
    assert!(
        skill_file(&locked).contains("Calls old-way.")
            && skill_file(&theirs).contains("Calls old-way.")
    );
    let line = events(&e.core, s.id).unwrap()[0].clone();
    assert_eq!(
        (
            line.action.as_str(),
            line.name.as_str(),
            line.name_now.as_deref()
        ),
        ("renamed", "old-way", Some("new-way"))
    );
    assert_eq!(line.moved_from.as_deref(), Some(s.dir.as_str()));
    assert!(
        line.summary
            .contains("references not changed: kept, theirs"),
        "{}",
        line.summary
    );
    assert!(line.revertable && line.unread && line.actor == "bot");
    let group = line.group_id.clone().unwrap();
    let grouped = feed(&e.core, None, FEED_LIMIT)
        .unwrap()
        .into_iter()
        .filter(|l| l.group_id.as_deref() == Some(&group))
        .count();
    assert_eq!(grouped, 4, "the rename, two files of `user`, `ext`");
    // The waiting task is told the new name; the rest of its instruction is as it was.
    let told = crate::tasks::get(&e.core, 900).unwrap().instruction;
    assert_eq!(
        told,
        "Before you start, read these skills with `skill`: `new-way`, `user`.\n\nDo old-way things."
    );

    // The old name leads to the skill and the read counts for it; the list has the new name only.
    assert_eq!(alias_rows(&e, s.id), ["old-way"]);
    let (found, aliased) = find_aliased(&e.core, view(a.id), "old-way").unwrap();
    assert_eq!((found.id, aliased), (s.id, true));
    let body = read(&e.core, view(a.id), None, "old-way", None).unwrap();
    assert!(
        body.contains("# Skill `new-way`") && body.contains("`old-way` is now `new-way`"),
        "{body}"
    );
    assert_eq!(e.row("new-way", Kind::Shared).read_count, 2);
    let listed = section(&e, a.id);
    assert!(
        listed.contains("- new-way:") && !listed.contains("- old-way"),
        "{listed}"
    );
    // The old name is not free: no new skill and no other rename takes it.
    for actor in [Actor::User, bot] {
        let err = create(
            &e.core,
            Target::Shared,
            actor,
            "old-way",
            "Again",
            "Text",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("was the name of the skill `new-way`"),
            "{err}"
        );
    }
    assert!(
        rename(
            &e.core,
            Actor::User,
            &e.row("user", Kind::Shared),
            "old-way"
        )
        .is_err()
    );
    // `patch` cannot do a rename's work.
    assert!(patch(&e.core, bot, &done, None, "name: new-way", "name: third").is_err());

    // Undoing the line undoes the group: directory, name, references. The names swap places as aliases.
    revert(&e.core, line.id, false).unwrap();
    let back = e.row("old-way", Kind::Shared);
    assert_eq!((back.id, back.dir.as_str()), (s.id, s.dir.as_str()));
    assert!(skill_file(&back).contains("name: old-way\n"));
    assert!(skill_file(&e.row("user", Kind::Shared)).contains("See `old-way` and /old-way"));
    assert!(skill_file(&e.row("ext", Kind::External)).contains("Run old-way first."));
    assert_eq!(alias_rows(&e, s.id), ["new-way"]);
    assert_eq!(
        find(&e.core, view(a.id), "new-way").unwrap().name,
        "old-way"
    );
    // And the undo is undone (a rename again), then the user frees the old name.
    let undo = events(&e.core, s.id).unwrap()[0].clone();
    assert_eq!(undo.action, "renamed");
    revert(&e.core, undo.id, false).unwrap();
    assert_eq!(e.row("new-way", Kind::Shared).id, s.id);
    assert_eq!(alias_rows(&e, s.id), ["old-way"]);
    assert_eq!(peek(&e.core, s.id).unwrap().aliases, ["old-way"]);
    remove_alias(&e.core, s.id, "old-way").unwrap();
    assert!(find(&e.core, view(a.id), "old-way").is_err());
    assert!(
        create(
            &e.core,
            Target::Shared,
            Actor::User,
            "old-way",
            "Again",
            "Text",
            None
        )
        .is_ok()
    );

    // A lock goes with the row through a rename by the user, and stops everyone else's.
    let now = e.row("new-way", Kind::Shared);
    e.lock(now.id);
    let now = e.row("new-way", Kind::Shared);
    assert!(rename(&e.core, bot, &now, "fourth").is_err());
    let fourth = rename(&e.core, Actor::User, &now, "fourth").unwrap();
    assert!(fourth.locked && fourth.id == s.id);

    // An external skill whose frontmatter has no name and CRLF lines keeps both ways of writing.
    let crlf = external(&e, "plain", "---\r\ndescription: Plain\r\n---\r\nBody.\r\n");
    let renamed = rename(&e.core, review(&e, a.id), &crlf, "plainer").unwrap();
    assert_eq!(
        skill_file(&renamed),
        "---\r\nname: plainer\r\ndescription: Plain\r\n---\r\nBody.\r\n"
    );
    assert_eq!(renamed.dir, dir_str(&e.data.join("ext/plainer")));
    // At most ten old names; the oldest go.
    let mut cur = renamed;
    for i in 0..11 {
        cur = rename(&e.core, Actor::User, &cur, &format!("plain-{i}")).unwrap();
    }
    let old = alias_rows(&e, cur.id);
    assert_eq!(old.len(), ALIASES_MAX);
    assert!(!old.contains(&"plain".to_string()) && old.contains(&"plain-9".to_string()));
}

/// 6.6: `skill_manage` has `rename`, for a skill the bot has just read; afterwards `skill` answers to both names.
#[tokio::test]
async fn the_tool_renames_a_skill_the_bot_has_read() {
    use crate::agent::ToolCx;
    let e = env();
    let a = new_bot(&e, "A");
    create(
        &e.core,
        Target::Shared,
        Actor::User,
        "tip",
        "A tip",
        "Do it.",
        None,
    )
    .unwrap();
    let cx = ToolCx {
        thread_id: a.thread_id,
        cwd: e.data.clone(),
        cancel: Default::default(),
        spill_dir: None,
        web: None,
    };
    let manage = crate::tools::skill_manage_tool(&e.core, a.id);
    let read = crate::tools::skill_tool(&e.core, a.id, None);
    let call = serde_json::json!({"action": "rename", "name": "tip", "new_name": "hint"});
    let out = manage.call(call.clone(), &cx).await;
    assert!(out.is_error, "not read yet");
    read.call(serde_json::json!({"name": "tip"}), &cx).await;
    assert!(
        manage
            .call(serde_json::json!({"action": "rename", "name": "tip"}), &cx)
            .await
            .is_error,
        "no new name"
    );
    let out = manage.call(call, &cx).await;
    assert!(!out.is_error, "{:?}", out.content);
    assert!(shared_dir(&e.data).join("hint").join(SKILL_FILE).is_file());
    for name in ["tip", "hint"] {
        let out = read.call(serde_json::json!({ "name": name }), &cx).await;
        assert!(!out.is_error, "{name}");
    }
    assert_eq!(e.row("hint", Kind::Shared).read_count, 3);
    assert!(manage.def().parameters.to_string().contains("\"rename\""));
}
