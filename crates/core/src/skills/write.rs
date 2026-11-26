//! Writing skills (design-skills 4.3 and 6.6), for the two places a user or a bot puts skills in: the global
//! directory (`Target::Shared`, every bot sees it) and one bot's own (`Target::Bot`). Repository, external and
//! managed skills are not written here. Every write goes through these functions, so the same checks hold for the
//! `skill_manage` tool and the settings screen.

use anyhow::{anyhow, bail, ensure};
use rusqlite::params;

use super::*;

/// A `SKILL.md` larger than this is refused (a larger one that is only made smaller is let through).
pub const SKILL_MAX_BYTES: usize = 20_000;
/// A supporting file under `references/`.
pub const REFERENCE_MAX_BYTES: usize = 100_000;

/// Where a new skill goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// `skills/` in the data directory: every bot and task.
    Shared,
    /// `bots/<id>/skills/`: that bot and its tasks.
    Bot(i64),
}

fn target_dir(core: &Core, target: Target) -> anyhow::Result<PathBuf> {
    Ok(match target {
        Target::Shared => shared_dir(&core.data_dir),
        Target::Bot(id) => {
            crate::bots::get(core, id)?;
            bot_dir(&core.data_dir, id)
        }
    })
}

pub(super) fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Writes through a temporary file, so a reader never sees half a skill.
pub(super) fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    ensure!(
        !is_link(path),
        "{} is a link; links are not written",
        path.display()
    );
    let tmp = path.with_extension("skill-tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Whether `actor` (the bot calling; None for the user at the settings screen) may change `skill`.
fn check_writable(skill: &Skill, actor: Option<i64>) -> anyhow::Result<()> {
    ensure!(
        matches!(skill.kind, Kind::Bot | Kind::Shared),
        "`{}` is a {} skill; only the global skills and a bot's own skills are written here",
        skill.name,
        skill.kind.as_str()
    );
    if let (Some(bot), Scope::Bot(owner)) = (actor, skill.scope()) {
        ensure!(owner == bot, "`{}` belongs to another bot", skill.name);
    }
    ensure!(
        !skill.locked,
        "`{}` is locked by the user; nothing is written to it",
        skill.name
    );
    ensure!(
        skill.missing_at.is_none() && skill.state != "archived",
        "`{}` is not on disk any more",
        skill.name
    );
    let dir = Path::new(&skill.dir);
    ensure!(
        !is_link(dir) && !is_link(&dir.join(SKILL_FILE)),
        "`{}` is a link; links are not written",
        skill.name
    );
    Ok(())
}

/// A new `SKILL.md` must still load as the same skill: readable frontmatter, the same name, a description.
fn check_skill_text(skill: &Skill, text: &str, old_len: usize) -> anyhow::Result<()> {
    ensure!(
        text.len() <= SKILL_MAX_BYTES || text.len() < old_len,
        "{SKILL_FILE} would be {} bytes; the limit is {SKILL_MAX_BYTES}. Shorten it, or move detail into `references/<name>.md` with write_file",
        text.len()
    );
    let (fm, _) = parse_frontmatter(text).ok_or_else(|| {
        anyhow!("{SKILL_FILE} would lose its frontmatter (`---` block with name and description)")
    })?;
    let name = fm.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let dir_name = Path::new(&skill.dir)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    ensure!(
        name.unwrap_or(&dir_name) == skill.name,
        "the `name` in the frontmatter must stay `{}`; a skill is renamed by creating the new one and removing the old",
        skill.name
    );
    let description = sanitize_description(fm.description.as_deref().unwrap_or(""));
    ensure!(
        !description.is_empty(),
        "the frontmatter needs a `description`"
    );
    ensure!(
        description.chars().count() <= DESCRIPTION_MAX_CHARS,
        "the `description` is over {DESCRIPTION_MAX_CHARS} characters"
    );
    Ok(())
}

/// `references/<name>.md`, the only supporting files that are written (4.3 rule 7).
pub(super) fn reference_path(skill: &Skill, rel: &str) -> anyhow::Result<PathBuf> {
    let file = rel.strip_prefix("references/").unwrap_or("");
    let ok = file.ends_with(".md")
        && file.len() > 3
        && file.starts_with(|c: char| c.is_ascii_alphanumeric())
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !file.contains("..");
    ensure!(
        ok,
        "a supporting file is `references/<name>.md` (letters, digits, `.`, `_`, `-`), not `{rel}`"
    );
    Ok(Path::new(&skill.dir).join("references").join(file))
}

/// Brings the table in line after a write and returns the row at `dir`.
fn resync(core: &Core, dir: &Path) -> anyhow::Result<Skill> {
    sync(core)?;
    let dir = dir_str(dir);
    core.db
        .with(|c| Ok(list(c)?.into_iter().find(|s| s.dir == dir)))?
        .ok_or_else(|| anyhow!("the skill was written but not found again; rescan"))
}

/// After a change to an existing skill: the row in line with the file, and counted as changed.
pub(super) fn changed(core: &Core, dir: &Path) -> anyhow::Result<Skill> {
    let row = resync(core, dir)?;
    core.db.with(|c| {
        c.execute(
            "UPDATE skills SET patch_count = patch_count + 1, updated_at = ?2 WHERE id = ?1",
            params![row.id, now_ms()],
        )?;
        get(c, row.id)?.ok_or_else(|| anyhow!("the skill is gone"))
    })
}

/// What the skill `name` would clash with: a skill of that name the target's bot (or every bot, for a global
/// skill) already sees.
fn clash(
    core: &Core,
    target: Target,
    actor: Option<i64>,
    name: &str,
) -> anyhow::Result<Option<Skill>> {
    let all = core.db.with(|c| list(c))?;
    let bot = match target {
        Target::Bot(id) => Some(id),
        Target::Shared => actor,
    };
    Ok(resolve(&all, View { bot, project: None })
        .into_iter()
        .find(|r| r.skill.name == name && r.shadowed_by.is_none())
        .map(|r| r.skill.clone()))
}

/// A new skill: `description` is what the prompt's list shows (one line), `body` the document.
pub fn create(
    core: &Core,
    target: Target,
    actor: Option<i64>,
    name: &str,
    description: &str,
    body: &str,
) -> anyhow::Result<Skill> {
    let name = name.trim();
    ensure!(
        valid_name(name),
        "the name `{name}` must be lowercase letters, digits and hyphens, starting with a letter or digit, up to 64 characters"
    );
    let description = sanitize_description(description);
    ensure!(
        !description.is_empty(),
        "the description is empty: say in one line when to use the skill"
    );
    ensure!(
        description.chars().count() <= DESCRIPTION_MAX_CHARS,
        "the description is over {DESCRIPTION_MAX_CHARS} characters"
    );
    ensure!(!body.trim().is_empty(), "the body is empty");
    let text = format!(
        "---\nname: {name}\ndescription: {}\n---\n\n{}\n",
        serde_json::to_string(&description)?,
        body.trim_matches(['\r', '\n'])
    );
    ensure!(
        text.len() <= SKILL_MAX_BYTES,
        "{SKILL_FILE} would be {} bytes; the limit is {SKILL_MAX_BYTES}. Keep the body to the essentials",
        text.len()
    );
    let root = target_dir(core, target)?;
    // A scan first, so a skill put there by hand is seen as the clash it is.
    sync(core)?;
    if let Some(s) = clash(core, target, actor, name)? {
        bail!(
            "a {} skill named `{name}` already exists; change that one, or take another name",
            s.kind.as_str()
        );
    }
    let dir = root.join(name);
    ensure!(!dir.exists(), "{} already exists", dir.display());
    std::fs::create_dir_all(&dir)?;
    if let Err(e) = write_atomic(&dir.join(SKILL_FILE), &text) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    let skill = resync(core, &dir)?;
    history::record_created(core, &skill, actor, &text)?;
    Ok(skill)
}

/// Replaces the one place `old` stands in `SKILL.md` (or a `references/` file `file`) with `new`.
pub fn patch(
    core: &Core,
    actor: Option<i64>,
    skill: &Skill,
    file: Option<&str>,
    old: &str,
    new: &str,
) -> anyhow::Result<Skill> {
    check_writable(skill, actor)?;
    ensure!(!old.is_empty(), "`old` is empty");
    let dir = Path::new(&skill.dir);
    let (path, is_skill_file) = match file
        .map(str::trim)
        .filter(|f| !f.is_empty() && *f != SKILL_FILE)
    {
        None => (dir.join(SKILL_FILE), true),
        Some(rel) => (reference_path(skill, rel)?, false),
    };
    ensure!(
        !is_link(&path),
        "{} is a link; links are not written",
        path.display()
    );
    let text = std::fs::read_to_string(&path)
        .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
    let n = text.matches(old).count();
    ensure!(
        n == 1,
        if n == 0 {
            "`old` is not in the file; read it again with `skill` and copy the text exactly"
                .to_string()
        } else {
            format!("`old` is in the file {n} times; make it longer so it is one place")
        }
    );
    let next = text.replacen(old, new, 1);
    if is_skill_file {
        check_skill_text(skill, &next, text.len())?;
    } else {
        ensure!(
            next.len() <= REFERENCE_MAX_BYTES || next.len() < text.len(),
            "the file would be {} bytes; the limit is {REFERENCE_MAX_BYTES}",
            next.len()
        );
    }
    let rel = if is_skill_file {
        SKILL_FILE.to_string()
    } else {
        file.map(|f| f.trim().to_string()).unwrap_or_default()
    };
    history::apply(
        core,
        skill,
        &Origin::of(actor),
        "patched",
        &rel,
        &path,
        Some(&next),
        &format!("patched {rel}"),
    )?;
    changed(core, dir)
}

/// Adds or rewrites `references/<name>.md`.
pub fn write_file(
    core: &Core,
    actor: Option<i64>,
    skill: &Skill,
    rel: &str,
    content: &str,
) -> anyhow::Result<Skill> {
    check_writable(skill, actor)?;
    let path = reference_path(skill, rel.trim())?;
    ensure!(
        content.len() <= REFERENCE_MAX_BYTES,
        "the file would be {} bytes; the limit is {REFERENCE_MAX_BYTES}",
        content.len()
    );
    let parent = path.parent().expect("a file path has a parent");
    ensure!(
        !is_link(parent),
        "`references` is a link; links are not written"
    );
    std::fs::create_dir_all(parent)?;
    let rel = rel.trim();
    history::apply(
        core,
        skill,
        &Origin::of(actor),
        "patched",
        rel,
        &path,
        Some(content),
        &format!("wrote {rel}"),
    )?;
    changed(core, Path::new(&skill.dir))
}

/// Removes a `references/<name>.md`. `SKILL.md` and the skill itself are never removed here.
pub fn remove_file(
    core: &Core,
    actor: Option<i64>,
    skill: &Skill,
    rel: &str,
) -> anyhow::Result<Skill> {
    check_writable(skill, actor)?;
    let path = reference_path(skill, rel.trim())?;
    ensure!(
        path.is_file() && !is_link(&path),
        "`{rel}` is not a file of this skill"
    );
    let rel = rel.trim();
    history::apply(
        core,
        skill,
        &Origin::of(actor),
        "patched",
        rel,
        &path,
        None,
        &format!("removed {rel}"),
    )?;
    changed(core, Path::new(&skill.dir))
}

/// Moves a bot's own skill to the global directory, so every bot sees it. The row, with its lock, switches and
/// read counts, follows (7.4).
pub fn move_to_shared(core: &Core, id: i64) -> anyhow::Result<Skill> {
    let skill = core
        .db
        .with(|c| get(c, id))?
        .ok_or_else(|| anyhow!("no skill #{id}"))?;
    ensure!(
        skill.kind == Kind::Bot,
        "only a bot's own skill can be moved to the global directory"
    );
    check_writable(&skill, None)?;
    let from = PathBuf::from(&skill.dir);
    let dir_name = from
        .file_name()
        .ok_or_else(|| anyhow!("bad skill directory"))?;
    let root = shared_dir(&core.data_dir);
    std::fs::create_dir_all(&root)?;
    let to = root.join(dir_name);
    ensure!(
        !to.exists(),
        "{} already exists in the global directory",
        to.display()
    );
    sync(core)?;
    if let Some(s) = clash(core, Target::Shared, None, &skill.name)? {
        bail!(
            "a {} skill named `{}` already exists for every bot",
            s.kind.as_str(),
            skill.name
        );
    }
    std::fs::rename(&from, &to)?;
    let moved = resync(core, &to)?;
    history::record(
        core,
        &moved,
        "promoted",
        &Origin {
            moved_from: Some(skill.dir.clone()),
            ..Origin::user()
        },
        &format!("moved from {} to the global directory", from.display()),
    )?;
    Ok(moved)
}

/// The user's switch: a disabled skill is out of the prompt and cannot be read, but keeps its name.
pub fn set_disabled(core: &Core, id: i64, disabled: bool) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE skills SET disabled = ?2 WHERE id = ?1",
            params![id, disabled],
        )?)
    })?;
    ensure!(n == 1, "no skill #{id}");
    Ok(())
}

/// The user's pin: a pinned skill is never archived for being unused (8.2).
pub fn set_pinned(core: &Core, id: i64, pinned: bool) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE skills SET pinned = ?2 WHERE id = ?1",
            params![id, pinned],
        )?)
    })?;
    ensure!(n == 1, "no skill #{id}");
    Ok(())
}

/// The user's lock: nothing automatic writes, archives, merges or renames a locked skill (7.4). Set only here.
pub fn set_locked(core: &Core, id: i64, locked: bool) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE skills SET locked = ?2 WHERE id = ?1",
            params![id, locked],
        )?)
    })?;
    ensure!(n == 1, "no skill #{id}");
    Ok(())
}
