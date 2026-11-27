//! Writing skills (design-skills 4.3 and 6.6). Every write goes through these functions, so the same checks hold
//! for the `skill_manage` tool, the review after a task and the settings screen: the place may be written
//! (`check_writable`), the lock holds for everyone but the user (7.4), links are not followed (rule 3), the size
//! (rule 7), the text carries no secret (rule 8) and a `SKILL.md` still loads (rule 10). The old text is saved
//! before each write (`history::apply`, 7.5). Written are the global skills, a bot's own, the external ones
//! (`~/.claude/skills` and the like, which Claude Code reads too: 7.6) and the managed ones under
//! `skills-managed/`. Nothing is written into a repository: the review of a task changes the project's copy of
//! a repository's skill, made at its first change and read in the skill's place from then on (`repo_copy`, 7.7).

use std::sync::LazyLock;

use anyhow::{anyhow, bail, ensure};
use regex::Regex;
use rusqlite::params;

use super::*;

/// A `SKILL.md` larger than this is refused (a larger one that is only made smaller is let through).
pub const SKILL_MAX_BYTES: usize = 20_000;
/// A supporting file under `references/`.
pub const REFERENCE_MAX_BYTES: usize = 100_000;
/// The description of a managed skill, set when it is made (5.1): the list line says what work it is for.
pub const MANAGED_DESCRIPTION_MAX_CHARS: usize = 200;
/// A new skill this close (Jaccard of words) to a managed one is refused unless `distinct_from` names it (6.7).
pub const SIMILAR_AT: f64 = 0.6;

/// Who writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// The user at the settings screen. The lock does not stop the user (7.4).
    User,
    /// A main bot through `skill_manage`, on the user's request.
    Bot(i64),
    /// The review after a task of `bot` (SK-R2): writes the skills that task sees.
    Review {
        bot: i64,
        task: i64,
        project: Option<i64>,
    },
    /// The curation pass that began at `round` (ms), merging skills (8.3, `skills_curate`): it writes every
    /// unlocked skill, and its history lines share the pass's group so the pass is undone at once.
    Curator { round: i64 },
}

impl Actor {
    pub fn as_str(self) -> &'static str {
        match self {
            Actor::User => "user",
            Actor::Bot(_) => "bot",
            Actor::Review { .. } => "review",
            Actor::Curator { .. } => "curator",
        }
    }

    pub fn task(self) -> Option<i64> {
        match self {
            Actor::Review { task, .. } => Some(task),
            _ => None,
        }
    }

    /// The group a curation pass's history lines share (`skills_curate::Report::group_id`).
    pub fn group(self) -> Option<String> {
        match self {
            Actor::Curator { round } => Some(format!("curation-{round}")),
            _ => None,
        }
    }

    /// The skills the actor may write: the ones it sees. None for the user (every skill).
    fn view(self) -> Option<View> {
        match self {
            Actor::User | Actor::Curator { .. } => None,
            Actor::Bot(bot) => Some(View {
                bot: Some(bot),
                project: None,
                ..Default::default()
            }),
            Actor::Review { bot, project, .. } => Some(View {
                bot: Some(bot),
                project,
                ..Default::default()
            }),
        }
    }
}

/// Where a new skill goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// `skills/` in the data directory: every bot and task.
    Shared,
    /// `bots/<id>/skills/`: that bot and its tasks.
    Bot(i64),
    /// `skills-managed/project-<id>/` or `skills-managed/bot-<id>/`: made by the review (4.2, row 5).
    Managed(Scope),
}

impl Target {
    /// Where the review puts a skill it makes for a task (4.2): its project's, or else its bot's.
    pub fn managed_for(bot: i64, project: Option<i64>) -> Self {
        Target::Managed(project.map_or(Scope::Bot(bot), Scope::Project))
    }
}

fn target_dir(core: &Core, target: Target) -> anyhow::Result<PathBuf> {
    Ok(match target {
        Target::Shared => shared_dir(&core.data_dir),
        Target::Bot(id) => {
            crate::bots::get(core, id)?;
            bot_dir(&core.data_dir, id)
        }
        Target::Managed(Scope::Project(id)) => {
            crate::projects::get(core, id)?;
            managed_dir(&core.data_dir).join(format!("project-{id}"))
        }
        Target::Managed(Scope::Bot(id)) => {
            crate::bots::get(core, id)?;
            managed_dir(&core.data_dir).join(format!("bot-{id}"))
        }
        Target::Managed(Scope::All) => bail!("a managed skill belongs to a project or a bot"),
    })
}

/// Who writes where: the review and the curator make managed skills, the user and a bot never do (6.6).
fn check_target(target: Target, actor: Actor) -> anyhow::Result<()> {
    match (target, actor) {
        (Target::Managed(_), Actor::Review { .. } | Actor::Curator { .. }) => Ok(()),
        (Target::Managed(_), _) => {
            bail!("managed skills are made by the review after a task and by curation only")
        }
        (_, Actor::Review { .. }) => {
            bail!("the review makes managed skills; the user's skills are changed, not added to")
        }
        (Target::Bot(id), Actor::Bot(bot)) => {
            ensure!(id == bot, "a bot makes skills for itself or for every bot");
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(super) fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// A file with another name elsewhere: writing it would change that other place too (4.3 rule 3, omp).
fn is_hard_link(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.nlink() > 1)
}

/// Neither a symbolic nor a hard link (4.3 rule 3).
pub(super) fn check_not_link(path: &Path) -> anyhow::Result<()> {
    ensure!(
        !is_link(path) && !is_hard_link(path),
        "{} is a link; links are not written",
        path.display()
    );
    Ok(())
}

/// The file changed between the read a write was worked out from and the moment it would have replaced it
/// (7.6): nothing was written. The write paths work it out again from the new text, once (`again`).
#[derive(Debug)]
pub(super) struct Raced;

impl std::fmt::Display for Raced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the file was changed by someone else while it was being written, so nothing was written; read it again with `skill`",
        )
    }
}

impl std::error::Error for Raced {}

/// Runs a write a second time when the first found the file changed under it (7.6: once only).
fn again<T>(mut write: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match write() {
        Err(e) if e.is::<Raced>() => write(),
        r => r,
    }
}

#[cfg(test)]
pub(super) type Hook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    /// Tests: called between the temporary file and the rename, to change the file as an outside editor would.
    pub(super) static BEFORE_RENAME: std::cell::RefCell<Option<Hook>> =
        const { std::cell::RefCell::new(None) };
}

/// `Raced` unless `path` still holds `was` (None: no file).
pub(super) fn check_still(path: &Path, was: Option<&str>) -> anyhow::Result<()> {
    #[cfg(test)]
    BEFORE_RENAME.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f(path)
        }
    });
    let now = match std::fs::read(path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if now.as_deref() != was.map(str::as_bytes) {
        return Err(Raced.into());
    }
    Ok(())
}

/// Writes through a temporary file in the same directory, named with a leading dot so no scan reads it, and a
/// rename, so a reader never sees half a file (7.5 step 4, 7.6). The file keeps its permissions. With `was`
/// (the text the new one was worked out from; inner None = there was no file), the file is looked at once more
/// just before the rename and left alone (`Raced`) when it is no longer that.
pub(super) fn replace_atomic(
    path: &Path,
    text: &str,
    was: Option<Option<&str>>,
) -> anyhow::Result<()> {
    check_not_link(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?;
    let tmp = path.with_file_name(format!(".{}.tmp", name.to_string_lossy()));
    std::fs::write(&tmp, text)?;
    let put = (|| {
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        if let Some(was) = was {
            check_still(path, was)?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if put.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    put
}

pub(super) fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    replace_atomic(path, text, None)
}

static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"sk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}",
        r"|gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}",
        r"|glpat-[A-Za-z0-9_-]{20,}",
        r"|xox[abposr]-[A-Za-z0-9-]{10,}",
        r"|AKIA[0-9A-Z]{16}",
        r"|AIza[0-9A-Za-z_-]{35}",
        r"|-----BEGIN [A-Z ]*PRIVATE KEY-----",
    ))
    .unwrap()
});

/// Refuses text with something shaped like an API key, a token or a private key (4.3 rule 8): a skill goes into
/// prompts, and a managed one is made from a conversation.
fn check_no_secret(text: &str) -> anyhow::Result<()> {
    if let Some(m) = SECRET.find(text) {
        let shown: String = m.as_str().chars().take(8).collect();
        bail!(
            "the text holds what looks like a secret (`{shown}…`: an API key, token or private key); skills are read into prompts, so leave it out"
        );
    }
    Ok(())
}

/// `from` copied to `to`: the regular files and the directories. Links are left out (4.3 rule 3).
fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let to = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// The project's copy of its repository's skill `skill`, made now when there is none (7.7): nothing is written
/// into a repository, so the review of a task changes this copy, which the project's tasks read instead of the
/// repository's skill from then on. It is a managed skill of the project, so it is undone, archived and listed
/// as one. Refused for everyone but the review, for a locked skill and with the project's switch off.
fn repo_copy(core: &Core, skill: &Skill, actor: Actor) -> anyhow::Result<(Skill, bool)> {
    let name = &skill.name;
    let (Actor::Review { task, .. }, Scope::Project(project)) = (actor, skill.scope()) else {
        bail!("`{name}` is a repository skill; it is changed in the repository itself");
    };
    ensure!(
        actor.view().is_some_and(|v| in_view(skill, v)),
        "`{name}` belongs to another bot or project"
    );
    ensure!(
        !skill.locked,
        "`{name}` is locked by the user; nothing is written to it or copied from it (only the user unlocks it, in Settings > Skills)"
    );
    ensure!(
        core.db.with(|c| repo_autofix(c, project))?,
        "`{name}` is a repository skill, and the user switched off fixing this project's repository skills (Settings > Skills); it is read only"
    );
    let root = target_dir(core, Target::Managed(Scope::Project(project)))?;
    ensure!(
        !is_link(&root),
        "{} is a link; links are not written",
        root.display()
    );
    sync(core)?;
    let all = core.db.with(|c| list(c))?;
    let source = all
        .iter()
        .find(|s| s.id == skill.id && loadable(s))
        .ok_or_else(|| anyhow!("`{name}` is not on disk any more"))?;
    if let Some(s) = all.iter().find(|s| {
        s.kind == Kind::Managed && s.scope() == skill.scope() && s.name == *name && loadable(s)
    }) {
        ensure!(
            s.repo_hash.is_some(),
            "a managed skill named `{name}` is hidden behind the repository's skill of that name; the user removes or renames one of them first"
        );
        return Ok((s.clone(), false));
    }
    let dir = root.join(name);
    ensure!(!dir.exists(), "{} already exists", dir.display());
    let copied = copy_dir(Path::new(&source.dir), &dir)
        .and_then(|()| Ok(std::fs::read_to_string(dir.join(SKILL_FILE))?))
        .and_then(|text| Ok((resync(core, &dir)?, text)));
    let (copy, text) = match copied {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    core.db.with(|c| {
        Ok(c.execute(
            "UPDATE skills SET repo_hash = ?2, priority = -1, created_task = (SELECT id FROM tasks WHERE id = ?3)
              WHERE id = ?1",
            params![copy.id, sha256_hex(text.as_bytes()), task],
        )?)
    })?;
    history::record_created(
        core,
        &copy,
        actor,
        &text,
        &format!("copied the repository's skill {name} to change the copy"),
    )?;
    let copy = core
        .db
        .with(|c| get(c, copy.id))?
        .ok_or_else(|| anyhow!("the skill is gone"))?;
    Ok((copy, true))
}

/// Runs the change `write` on the skill a write to `skill` lands on: itself, or the project's copy of a
/// repository's skill (`repo_copy`). A copy made for a change that is then refused is taken away again, so a
/// copy never stands in for its skill without differing from it.
fn landed<T>(
    core: &Core,
    skill: &Skill,
    actor: Actor,
    write: impl FnOnce(&Skill) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if skill.kind != Kind::Repo {
        return write(skill);
    }
    let (copy, made) = repo_copy(core, skill, actor)?;
    let done = write(&copy);
    if done.is_err() && made {
        let _ = std::fs::remove_dir_all(&copy.dir);
        let _ = std::fs::remove_dir_all(versions_dir(&core.data_dir).join(copy.id.to_string()));
        core.db
            .with(|c| Ok(c.execute("DELETE FROM skills WHERE id = ?1", [copy.id])?))?;
    }
    done
}

/// Whether `actor` may change `skill`, and its directory: a skill the actor sees, not locked (but for the
/// user), on disk, not a link and not a repository's (7.7).
pub(super) fn check_writable(skill: &Skill, actor: Actor) -> anyhow::Result<PathBuf> {
    if let Some(view) = actor.view() {
        ensure!(
            in_view(skill, view),
            "`{}` belongs to another bot or project",
            skill.name
        );
    }
    ensure!(
        actor == Actor::User || !skill.locked,
        "`{}` is locked by the user; nothing is written to it (only the user unlocks it, in Settings > Skills)",
        skill.name
    );
    ensure!(
        skill.missing_at.is_none() && skill.state != "archived",
        "`{}` is not on disk any more",
        skill.name
    );
    ensure!(
        skill.kind != Kind::Repo,
        "`{}` is a repository skill; it is changed in the repository itself",
        skill.name
    );
    let dir = PathBuf::from(&skill.dir);
    ensure!(
        !is_link(&dir),
        "`{}` is a link; links are not written",
        skill.name
    );
    check_not_link(&dir.join(SKILL_FILE))?;
    Ok(dir)
}

/// A new `SKILL.md` must still load as the same skill: readable frontmatter, the same name, a description
/// (4.3 rule 10).
pub(super) fn check_skill_text(skill: &Skill, text: &str, old_len: usize) -> anyhow::Result<()> {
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
        "the `name` in the frontmatter must stay `{}`; use the `rename` action to change a skill's name",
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

/// `references/<name>.md` of the skill directory `dir`, the only supporting files that are written (4.3 rule 7).
pub(super) fn reference_in(dir: &Path, rel: &str) -> anyhow::Result<PathBuf> {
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
    Ok(dir.join("references").join(file))
}

/// Brings the table in line after a write and returns the row at `dir`.
pub(super) fn resync(core: &Core, dir: &Path) -> anyhow::Result<Skill> {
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

/// Who sees a new skill at `target`: the bot it is for, the project too for a project's managed skill. A global
/// skill is checked against what the writing bot sees.
fn target_view(target: Target, actor: Actor) -> View {
    match target {
        Target::Bot(id) => View {
            bot: Some(id),
            project: None,
            ..Default::default()
        },
        Target::Managed(Scope::Project(p)) => View {
            bot: actor.view().and_then(|v| v.bot),
            project: Some(p),
            ..Default::default()
        },
        Target::Managed(Scope::Bot(id)) => View {
            bot: Some(id),
            project: None,
            ..Default::default()
        },
        Target::Shared | Target::Managed(Scope::All) => actor.view().unwrap_or_default(),
    }
}

/// The words of a name and description, for the 6.7 overlap: ASCII words, and pairs of characters for the
/// runs of other letters (Japanese has no spaces between words).
pub(crate) fn words(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let lower = text.to_lowercase();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut HashSet<String>| {
        if run.is_empty() {
            return;
        }
        if run.is_ascii() {
            out.insert(std::mem::take(run));
            return;
        }
        let chars: Vec<char> = run.chars().collect();
        if chars.len() == 1 {
            out.insert(run.clone());
        }
        for pair in chars.windows(2) {
            out.insert(pair.iter().collect());
        }
        run.clear();
    };
    for c in lower.chars() {
        if c.is_alphanumeric() {
            if !run.is_empty() && run.is_ascii() != c.is_ascii() {
                flush(&mut run, &mut out);
            }
            run.push(c);
        } else {
            flush(&mut run, &mut out);
        }
    }
    flush(&mut run, &mut out);
    out
}

pub(crate) fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

/// The 6.7 checks on a new skill's name and description against what the view already sees: a skill of the same
/// name (rule 4), a name one of them had before (`aliases`, 7.8), and, for a bot or the review, a managed skill whose words overlap by `SIMILAR_AT` or more
/// unless `distinct_from` names it.
fn check_new(
    all: &[Skill],
    aliases: &[Alias],
    view: View,
    actor: Actor,
    name: &str,
    description: &str,
    distinct_from: Option<&str>,
) -> anyhow::Result<()> {
    let seen = resolve(all, view);
    if let Some(r) = seen.iter().find(|r| r.skill.name == name) {
        let s = r.skill;
        if s.kind == Kind::Managed {
            bail!(
                "a managed skill named `{name}` already exists; change that one with patch, or take another name"
            );
        }
        bail!(
            "the name `{name}` is used by the user's {} skill; change that one with patch, or take another name",
            s.kind.as_str()
        );
    }
    if let Some(now) = aliases.iter().find(|a| a.alias == name) {
        bail!(
            "`{name}` was the name of the skill `{}` until it was renamed, and `skill` still finds it under that name; take another name (the user can free the old one in Settings > Skills)",
            now.name
        );
    }
    if actor == Actor::User {
        return Ok(());
    }
    let new = words(&format!("{name} {description}"));
    let distinct = distinct_from.unwrap_or("");
    let similar = seen
        .iter()
        .filter(|r| r.skill.kind == Kind::Managed && !distinct.contains(&r.skill.name))
        .map(|r| {
            let old = words(&format!("{} {}", r.skill.name, r.skill.description));
            (jaccard(&new, &old), &r.skill.name)
        })
        .filter(|(j, _)| *j >= SIMILAR_AT)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    if let Some((_, other)) = similar {
        bail!(
            "`{name}` is like `{other}`; change that one with patch, or, if this one is for different work, create it again with `distinct_from` saying how it differs from `{other}`"
        );
    }
    Ok(())
}

/// A new skill: `description` is what the prompt's list shows (one line), `body` the document. `distinct_from`
/// says how it differs from a similar managed skill (6.7) and goes into the history line.
pub fn create(
    core: &Core,
    target: Target,
    actor: Actor,
    name: &str,
    description: &str,
    body: &str,
    distinct_from: Option<&str>,
) -> anyhow::Result<Skill> {
    check_target(target, actor)?;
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
    let max = if matches!(target, Target::Managed(_)) {
        MANAGED_DESCRIPTION_MAX_CHARS
    } else {
        DESCRIPTION_MAX_CHARS
    };
    ensure!(
        description.chars().count() <= max,
        "the description is over {max} characters; say first what kind of work the skill is for"
    );
    ensure!(!body.trim().is_empty(), "the body is empty");
    check_no_secret(&description)?;
    check_no_secret(body)?;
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
    ensure!(
        !is_link(&root),
        "{} is a link; links are not written",
        root.display()
    );
    // A scan first, so a skill put there by hand is seen as the clash it is.
    sync(core)?;
    let all = core.db.with(|c| list(c))?;
    let distinct_from = distinct_from.map(str::trim).filter(|d| !d.is_empty());
    let view = target_view(target, actor);
    let aliases = core.db.with(|c| aliases_seen(c, &all, view))?;
    check_new(
        &all,
        &aliases,
        view,
        actor,
        name,
        &description,
        distinct_from,
    )?;
    let dir = root.join(name);
    ensure!(!dir.exists(), "{} already exists", dir.display());
    std::fs::create_dir_all(&dir)?;
    if let Err(e) = write_atomic(&dir.join(SKILL_FILE), &text) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    let skill = resync(core, &dir)?;
    if let Some(task) = actor.task() {
        core.db.with(|c| {
            Ok(c.execute(
                "UPDATE skills SET created_task = (SELECT id FROM tasks WHERE id = ?2) WHERE id = ?1",
                params![skill.id, task],
            )?)
        })?;
    }
    let summary = match distinct_from {
        Some(d) => sanitize_description(&format!("created {name}; distinct from: {d}")),
        None => format!("created {name}"),
    };
    history::record_created(core, &skill, actor, &text, &summary)?;
    Ok(core.db.with(|c| get(c, skill.id))?.unwrap_or(skill))
}

/// Replaces the one place `old` stands in `SKILL.md` (or a `references/` file `file`) with `new`.
pub fn patch(
    core: &Core,
    actor: Actor,
    skill: &Skill,
    file: Option<&str>,
    old: &str,
    new: &str,
) -> anyhow::Result<Skill> {
    landed(core, skill, actor, |skill| {
        patch_at(core, actor, skill, file, old, new)
    })
}

fn patch_at(
    core: &Core,
    actor: Actor,
    skill: &Skill,
    file: Option<&str>,
    old: &str,
    new: &str,
) -> anyhow::Result<Skill> {
    let dir = check_writable(skill, actor)?;
    ensure!(!old.is_empty(), "`old` is empty");
    check_no_secret(new)?;
    let (path, is_skill_file) = match file
        .map(str::trim)
        .filter(|f| !f.is_empty() && *f != SKILL_FILE)
    {
        None => (dir.join(SKILL_FILE), true),
        Some(rel) => (reference_in(&dir, rel)?, false),
    };
    check_not_link(&path)?;
    let rel = if is_skill_file {
        SKILL_FILE.to_string()
    } else {
        file.map(|f| f.trim().to_string()).unwrap_or_default()
    };
    // Worked out from the file as it is now, never from an older copy (7.6); once more if it changes meanwhile.
    again(|| {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
        let next = patched(skill, &text, old, new, is_skill_file)?;
        history::apply(
            core,
            skill,
            &Origin::by(actor),
            "patched",
            &rel,
            &path,
            Some(&next),
            &format!("patched {rel}"),
        )
    })?;
    changed(core, Path::new(&skill.dir))
}

/// `text` with the one place `old` stands in it replaced, checked as the file it would be.
fn patched(
    skill: &Skill,
    text: &str,
    old: &str,
    new: &str,
    is_skill_file: bool,
) -> anyhow::Result<String> {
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
    Ok(next)
}

/// Replaces the body of `SKILL.md` (and its `description`, when given) and keeps the rest of the frontmatter as
/// it is: how curation writes the skill others are merged into (8.3). The checks are those of every write.
pub fn rewrite(
    core: &Core,
    actor: Actor,
    skill: &Skill,
    description: Option<&str>,
    body: &str,
    summary: &str,
) -> anyhow::Result<Skill> {
    let dir = check_writable(skill, actor)?;
    ensure!(!body.trim().is_empty(), "the body is empty");
    check_no_secret(body)?;
    let description = description
        .map(sanitize_description)
        .filter(|d| !d.is_empty());
    if let Some(d) = &description {
        check_no_secret(d)?;
        let max = if skill.kind == Kind::Managed {
            MANAGED_DESCRIPTION_MAX_CHARS
        } else {
            DESCRIPTION_MAX_CHARS
        };
        ensure!(
            d.chars().count() <= max,
            "the description is over {max} characters"
        );
    }
    let path = dir.join(SKILL_FILE);
    again(|| {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
        let (_, old_body) = parse_frontmatter(&text)
            .ok_or_else(|| anyhow!("{SKILL_FILE} of `{}` has no frontmatter", skill.name))?;
        let head = &text[..text.len() - old_body.len()];
        let head = match &description {
            Some(d) => rename::with_field(
                head,
                "description",
                &format!("description: {}", serde_json::to_string(d)?),
            )?,
            None => head.to_string(),
        };
        let next = format!("{head}\n{}\n", body.trim_matches(['\r', '\n']));
        check_skill_text(skill, &next, text.len())?;
        history::apply(
            core,
            skill,
            &Origin::by(actor),
            "patched",
            SKILL_FILE,
            &path,
            Some(&next),
            summary,
        )
    })?;
    changed(core, Path::new(&skill.dir))
}

/// Adds or rewrites `references/<name>.md`.
pub fn write_file(
    core: &Core,
    actor: Actor,
    skill: &Skill,
    rel: &str,
    content: &str,
) -> anyhow::Result<Skill> {
    landed(core, skill, actor, |skill| {
        write_file_at(core, actor, skill, rel, content)
    })
}

fn write_file_at(
    core: &Core,
    actor: Actor,
    skill: &Skill,
    rel: &str,
    content: &str,
) -> anyhow::Result<Skill> {
    let dir = check_writable(skill, actor)?;
    let path = reference_in(&dir, rel.trim())?;
    ensure!(
        content.len() <= REFERENCE_MAX_BYTES,
        "the file would be {} bytes; the limit is {REFERENCE_MAX_BYTES}",
        content.len()
    );
    check_no_secret(content)?;
    let parent = path.parent().expect("a file path has a parent");
    ensure!(
        !is_link(parent),
        "`references` is a link; links are not written"
    );
    std::fs::create_dir_all(parent)?;
    let rel = rel.trim();
    again(|| {
        history::apply(
            core,
            skill,
            &Origin::by(actor),
            "patched",
            rel,
            &path,
            Some(content),
            &format!("wrote {rel}"),
        )
    })?;
    changed(core, Path::new(&skill.dir))
}

/// Removes a `references/<name>.md`. `SKILL.md` and the skill itself are never removed here.
pub fn remove_file(core: &Core, actor: Actor, skill: &Skill, rel: &str) -> anyhow::Result<Skill> {
    landed(core, skill, actor, |skill| {
        remove_file_at(core, actor, skill, rel)
    })
}

fn remove_file_at(core: &Core, actor: Actor, skill: &Skill, rel: &str) -> anyhow::Result<Skill> {
    let dir = check_writable(skill, actor)?;
    let path = reference_in(&dir, rel.trim())?;
    ensure!(
        path.is_file() && !is_link(&path),
        "`{rel}` is not a file of this skill"
    );
    check_not_link(&path)?;
    let rel = rel.trim();
    again(|| {
        history::apply(
            core,
            skill,
            &Origin::by(actor),
            "patched",
            rel,
            &path,
            None,
            &format!("removed {rel}"),
        )
    })?;
    changed(core, Path::new(&skill.dir))
}

/// The user moves a bot's own skill, or a managed one ("make it mine", 10.1), to the global directory, so every
/// bot sees it. The row, with its lock, switches and read counts, follows (7.4). A managed skill becomes the
/// user's and is locked at once, so the automatic writes leave it alone from then on.
pub fn move_to_shared(core: &Core, id: i64) -> anyhow::Result<Skill> {
    let skill = core
        .db
        .with(|c| get(c, id))?
        .ok_or_else(|| anyhow!("no skill #{id}"))?;
    ensure!(
        matches!(skill.kind, Kind::Bot | Kind::Managed),
        "only a bot's own skill or a managed one can be moved to the global directory"
    );
    ensure!(
        skill.repo_hash.is_none(),
        "`{}` is one project's copy of its repository's skill; it stands in for that skill there and is not moved",
        skill.name
    );
    let from = check_writable(&skill, Actor::User)?;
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
    let all = core.db.with(|c| list(c))?;
    if let Some(s) = all.iter().find(|s| {
        s.id != skill.id && s.name == skill.name && s.scope() == Scope::All && loadable(s)
    }) {
        bail!(
            "a {} skill named `{}` already exists for every bot",
            s.kind.as_str(),
            skill.name
        );
    }
    let lock = skill.kind == Kind::Managed;
    if lock {
        set_locked(core, skill.id, true)?;
    }
    if let Err(e) = std::fs::rename(&from, &to) {
        if lock {
            set_locked(core, skill.id, skill.locked)?;
        }
        return Err(e.into());
    }
    let moved = resync(core, &to)?;
    history::record(
        core,
        &moved,
        "promoted",
        &Origin {
            moved_from: Some(skill.dir.clone()),
            ..Origin::user()
        },
        &format!(
            "moved from {} to the global directory{}",
            from.display(),
            if lock { " and locked" } else { "" }
        ),
    )?;
    Ok(moved)
}

/// The user puts a project's copy of its repository's skill away (7.7): the repository's own skill is read
/// again. The copy is kept as any archived skill, to be brought back or deleted.
pub fn drop_repo_copy(core: &Core, id: i64) -> anyhow::Result<Skill> {
    let skill = core
        .db
        .with(|c| get(c, id))?
        .ok_or_else(|| anyhow!("no skill #{id}"))?;
    ensure!(
        skill.repo_hash.is_some(),
        "`{}` is not a copy of a repository's skill",
        skill.name
    );
    stash::stash(
        core,
        &skill,
        "user",
        "archived",
        &Origin::user(),
        &format!("put the copy of the repository's skill {} away", skill.name),
    )
}

fn set_flag(core: &Core, id: i64, column: &str, on: bool) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            &format!("UPDATE skills SET {column} = ?2 WHERE id = ?1"),
            params![id, on],
        )?)
    })?;
    ensure!(n == 1, "no skill #{id}");
    Ok(())
}

/// The user's switch: a disabled skill is out of the prompt and cannot be read, but keeps its name.
pub fn set_disabled(core: &Core, id: i64, disabled: bool) -> anyhow::Result<()> {
    set_flag(core, id, "disabled", disabled)
}

/// The user's pin: the curator does not put the skill away however long it goes unread (8.2).
pub fn set_pinned(core: &Core, id: i64, pinned: bool) -> anyhow::Result<()> {
    set_flag(core, id, "pinned", pinned)
}

/// The user's lock (7.4): no automatic write of any kind, and no bot's `skill_manage`. Set only from the settings
/// screen; nothing in the skill's files changes.
pub fn set_locked(core: &Core, id: i64, locked: bool) -> anyhow::Result<()> {
    set_flag(core, id, "locked", locked)
}

/// Whether `thread` read `skill` with the `skill` tool since its last compaction (6.6: a bot changes only what it
/// has just read, so it works on the text as it is).
pub fn read_in_epoch(core: &Core, thread: i64, skill: i64) -> anyhow::Result<bool> {
    core.db.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS (SELECT 1 FROM skill_reads WHERE thread_id = ?1 AND skill_id = ?2 AND ts >= COALESCE(
               (SELECT MIN(e.created_at) FROM events e JOIN threads t ON t.id = e.thread_id
                 WHERE e.thread_id = ?1 AND e.epoch = t.epoch AND t.epoch > 0), 0))",
            params![thread, skill],
            |r| r.get(0),
        )?)
    })
}
