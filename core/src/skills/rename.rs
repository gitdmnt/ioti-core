//! Changing a skill's name (design-skills 7.8), the `skill` tool's `rename`. The name is the directory, the
//! `name` of the frontmatter and what other skills call it, so a plain `mv` would leave a skill that does not
//! load and a new row without the user's switches or the reads. `rename` does it all at once: the directory
//! moves, the frontmatter follows, the row keeps its id (and so its switches and reads), and the places other
//! skills name it are rewritten.

use anyhow::{anyhow, bail, ensure};
use rusqlite::params;

use super::*;

fn name_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
}

/// `text` with every `old` that stands as a whole name (no name character on either side: the 7.8 pattern
/// `(?<![a-z0-9-])old(?![a-z0-9-])`, so in backticks, after a `/`, in a tool call) replaced by `new`. None
/// when there is none.
pub fn replace_name(text: &str, old: &str, new: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut before: Option<char> = None;
    let mut hit = false;
    while let Some(at) = rest.find(old) {
        let head = &rest[..at];
        let prev = head.chars().next_back().or(before);
        let after = rest[at + old.len()..].chars().next();
        out.push_str(head);
        if prev.is_some_and(name_char) || after.is_some_and(name_char) {
            out.push_str(old);
        } else {
            out.push_str(new);
            hit = true;
        }
        before = old.chars().next_back();
        rest = &rest[at + old.len()..];
    }
    out.push_str(rest);
    hit.then_some(out)
}

/// `text` (a `SKILL.md`) with the `name` of its frontmatter set to `new`; the line endings and every other line
/// stay. A frontmatter without a `name` (the directory named the skill) gets one as its first line.
fn with_name(text: &str, new: &str) -> anyhow::Result<String> {
    let out = with_field(text, "name", &format!("name: {new}"))?;
    let name = parse_frontmatter(&out).and_then(|(fm, _)| fm.name);
    ensure!(
        name.as_deref().map(str::trim) == Some(new),
        "the frontmatter of {SKILL_FILE} could not be given the new name"
    );
    Ok(out)
}

/// `text` (a `SKILL.md`, or its frontmatter block) with the top-level `key` of the frontmatter replaced by
/// `line` (`key: value`, no line end), or given it as the first line when there is none.
fn with_field(text: &str, key: &str, line: &str) -> anyhow::Result<String> {
    let mut out = String::with_capacity(text.len() + line.len());
    let mut lines = text.split_inclusive('\n');
    let first = lines
        .next()
        .filter(|l| l.trim_start_matches('\u{feff}').trim_end() == "---")
        .ok_or_else(|| anyhow!("{SKILL_FILE} has no frontmatter"))?;
    out.push_str(first);
    let eol = if first.ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut block = Vec::new();
    let mut tail = String::new();
    let mut closed = false;
    for line in lines {
        if closed {
            tail.push_str(line);
        } else if matches!(line.trim_end_matches(['\n', '\r']), "---" | "...") {
            closed = true;
            tail.push_str(line);
        } else {
            block.push(line);
        }
    }
    ensure!(closed, "{SKILL_FILE} has no frontmatter");
    let is_name = |l: &str| {
        l.split_once(':')
            .is_some_and(|(k, _)| k.trim_matches(['"', '\'']) == key)
    };
    let line = format!("{line}{eol}");
    match block.iter().position(|l| is_name(l)) {
        Some(at) => {
            // The value may run on over indented lines after it.
            let end = block[at + 1..]
                .iter()
                .position(|l| !(l.trim().is_empty() || l.starts_with([' ', '\t'])))
                .map_or(block.len(), |n| at + 1 + n);
            block[..at].iter().for_each(|l| out.push_str(l));
            out.push_str(&line);
            block[end..].iter().for_each(|l| out.push_str(l));
        }
        None => {
            out.push_str(&line);
            block.iter().for_each(|l| out.push_str(l));
        }
    }
    out.push_str(&tail);
    Ok(out)
}

/// Whether someone can see both scopes: a skill in one may name a skill in the other.
fn overlap(a: Scope, b: Scope) -> bool {
    !matches!((a, b), (Scope::Bot(x), Scope::Bot(y)) | (Scope::Project(x), Scope::Project(y)) if x != y)
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// A symbolic link, or a file with another name elsewhere: writing it would change that other place too (4.3
/// rule 3).
fn is_any_link(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    is_link(path) || std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.nlink() > 1)
}

/// Writes through a temporary file in the same directory, named with a leading dot so no scan reads it, and a
/// rename, so a reader never sees half a file. The file keeps its permissions.
fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    ensure!(
        !is_any_link(path),
        "{} is a link; links are not written",
        path.display()
    );
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?;
    let tmp = path.with_file_name(format!(".{}.tmp", name.to_string_lossy()));
    std::fs::write(&tmp, text)?;
    let put = (|| {
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if put.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    put
}

/// What a rename did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Renamed {
    /// The row under its new name and directory (same id).
    pub skill: Skill,
    /// Other skills' files where the old name was rewritten (`<skill>` for its `SKILL.md`, else `<skill>/<file>`).
    pub fixed: Vec<String>,
    /// Places that name the old name and could not be rewritten (a repository's skill, a link): they still say it.
    pub unfixed: Vec<String>,
}

/// Renames `skill` to `new` (7.8): a skill on disk, not a repository's (that one is renamed in the repository,
/// in a task's worktree, and arrives with the merge) nor a bundled one, not a link, and `new` a valid name no
/// skill someone could see together with this one has. Neither the lock nor the switches stop it; they follow
/// the row. Runs under discovery's lock, so no scan sees the skill half renamed.
pub fn rename(core: &Core, skill: &Skill, new: &str) -> anyhow::Result<Renamed> {
    let _guard = SYNC.lock().unwrap_or_else(|e| e.into_inner());
    sync_unlocked(core, core.home.as_deref())?;
    let skill = core
        .db
        .with(|c| get(c, skill.id))?
        .ok_or_else(|| anyhow!("the skill is gone"))?;
    let new = new.trim();
    ensure!(
        skill.kind != Kind::Repo,
        "`{}` is a repository skill; rename it in the repository (`git mv` in the task's worktree, and the `name` in its SKILL.md), which arrives with the merge",
        skill.name
    );
    ensure!(
        skill.kind != Kind::Bundled,
        "`{}` comes with the app and keeps its name",
        skill.name
    );
    ensure!(
        loadable(&skill),
        "`{}` is not on disk, does not load or is put away",
        skill.name
    );
    ensure!(
        valid_name(new),
        "the name `{new}` must be lowercase letters, digits and hyphens, starting with a letter or digit, up to 64 characters"
    );
    ensure!(new != skill.name, "the skill is already named `{new}`");
    let from = PathBuf::from(&skill.dir);
    ensure!(
        !is_link(&from) && !is_any_link(&from.join(SKILL_FILE)),
        "`{}` is a link; links are not moved or written",
        skill.name
    );
    let all = core.db.with(|c| list(c))?;
    if let Some(o) = all.iter().find(|o| {
        o.id != skill.id && o.name == new && loadable(o) && overlap(o.scope(), skill.scope())
    }) {
        bail!(
            "the name `{new}` is used by a {} skill ({}); take another name",
            o.kind.as_str(),
            o.dir
        );
    }
    let to = from.with_file_name(new);
    ensure!(
        std::fs::symlink_metadata(&to).is_err(),
        "{} already exists",
        to.display()
    );
    let text = std::fs::read_to_string(from.join(SKILL_FILE))
        .map_err(|e| anyhow!("cannot read {SKILL_FILE} of `{}`: {e}", skill.name))?;
    let next = with_name(&text, new)?;

    std::fs::rename(&from, &to)?;
    let moved = write_atomic(&to.join(SKILL_FILE), &next).and_then(|()| {
        core.db.with(|c| {
            Ok(c.execute(
                "UPDATE skills SET dir = ?2, name = ?3 WHERE id = ?1",
                params![skill.id, dir_str(&to), new],
            )?)
        })
    });
    if let Err(e) = moved {
        let _ = std::fs::rename(&to, &from);
        let _ = write_atomic(&from.join(SKILL_FILE), &text);
        return Err(e);
    }
    let (fixed, unfixed) = fix_references(&all, &skill, new);
    sync_unlocked(core, core.home.as_deref())?;
    let renamed = core
        .db
        .with(|c| get(c, skill.id))?
        .ok_or_else(|| anyhow!("the skill is gone"))?;
    core.hooks().skill_renamed(core, &renamed, &skill.name);
    Ok(Renamed {
        skill: renamed,
        fixed,
        unfixed,
    })
}

/// Rewrites the old name of `renamed` to `new` in the `SKILL.md` and the other Markdown files of every other skill
/// that could be seen together with it. Returns the places rewritten and those left as they are (a repository's
/// skill, which changes in the repository, or a link).
fn fix_references(all: &[Skill], renamed: &Skill, new: &str) -> (Vec<String>, Vec<String>) {
    let old = &renamed.name;
    let (mut fixed, mut unfixed) = (Vec::new(), Vec::new());
    for other in all
        .iter()
        .filter(|o| o.id != renamed.id && loadable(o) && overlap(o.scope(), renamed.scope()))
    {
        let dir = Path::new(&other.dir);
        let mut files = vec![SKILL_FILE.to_string()];
        files.extend(files_of(dir).into_iter().filter(|f| f.ends_with(".md")));
        for rel in files {
            let path = dir.join(&rel);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some(next) = replace_name(&text, old, new) else {
                continue;
            };
            let place = if rel == SKILL_FILE {
                other.name.clone()
            } else {
                format!("{}/{rel}", other.name)
            };
            let written = if matches!(other.kind, Kind::Repo | Kind::Bundled) || is_link(dir) {
                Err(anyhow!("not written here"))
            } else {
                write_atomic(&path, &next)
            };
            match written {
                Ok(()) => fixed.push(place),
                Err(e) => {
                    tracing::info!("skills: `{}` keeps `{old}` in {rel}: {e:#}", other.name);
                    unfixed.push(place);
                }
            }
        }
    }
    (fixed, unfixed)
}
