//! Changing a skill's name (design-skills 7.8). The name is the directory, the `name` of the frontmatter, what
//! other skills call it and what `skill` is asked for, so `patch` may not touch it (4.3 rule 10) and `rename`
//! does all of it as one group in the history: the directory moves, the frontmatter follows, the row keeps its
//! id (and so its lock, reads and feedback), the old name stays behind in `skill_aliases` so `skill` still finds
//! the skill, and the places other skills name it are rewritten. Undoing the `renamed` line undoes the group.

use anyhow::{anyhow, bail, ensure};
use rusqlite::{Connection, params};

use super::*;

/// Old names kept per skill; the oldest go first.
pub const ALIASES_MAX: usize = 10;

/// A name a skill had before.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Alias {
    pub skill_id: i64,
    pub alias: String,
    /// The skill's name now.
    pub name: String,
}

/// The old names of the skills `view` sees (of loadable skills only: an alias leads to a skill that can be read).
pub fn aliases_seen(conn: &Connection, all: &[Skill], view: View) -> anyhow::Result<Vec<Alias>> {
    let mut st = conn.prepare("SELECT skill_id, alias FROM skill_aliases ORDER BY id DESC")?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(skill_id, alias)| {
            let s = all
                .iter()
                .find(|s| s.id == skill_id && loadable(s) && in_view(s, view))?;
            Some(Alias {
                skill_id,
                alias,
                name: s.name.clone(),
            })
        })
        .collect())
}

/// The old names of one skill, newest first (the settings screen).
pub fn aliases_of(conn: &Connection, skill_id: i64) -> anyhow::Result<Vec<String>> {
    let mut st =
        conn.prepare("SELECT alias FROM skill_aliases WHERE skill_id = ?1 ORDER BY id DESC")?;
    let rows = st
        .query_map([skill_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The user frees an old name (7.8): `skill` no longer finds the skill under it, and a new skill may take it.
pub fn remove_alias(core: &Core, skill_id: i64, alias: &str) -> anyhow::Result<()> {
    let n = core.db.with(|c| {
        Ok(c.execute(
            "DELETE FROM skill_aliases WHERE skill_id = ?1 AND alias = ?2",
            params![skill_id, alias],
        )?)
    })?;
    ensure!(n == 1, "skill #{skill_id} has no old name `{alias}`");
    Ok(())
}

/// After `skill` (the row as it was) took the name `now`: the name it had becomes an old name, and `now` stops
/// being one of its own (a rename back). Beyond `ALIASES_MAX` the oldest go.
pub(super) fn alias_swap(conn: &Connection, skill: &Skill, now: &str) -> anyhow::Result<()> {
    conn.execute(
        "DELETE FROM skill_aliases WHERE skill_id = ?1 AND alias IN (?2, ?3)",
        params![skill.id, now, skill.name],
    )?;
    if skill.name != now {
        conn.execute(
            "INSERT INTO skill_aliases (skill_id, alias, scope_kind, scope_id, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, 'renamed', ?5)",
            params![
                skill.id,
                skill.name,
                skill.scope_kind,
                skill.scope_id,
                now_ms()
            ],
        )?;
    }
    conn.execute(
        "DELETE FROM skill_aliases WHERE skill_id = ?1 AND id NOT IN
           (SELECT id FROM skill_aliases WHERE skill_id = ?1 ORDER BY id DESC LIMIT ?2)",
        params![skill.id, ALIASES_MAX as i64],
    )?;
    Ok(())
}

/// `alias`, the name of a skill merged into `into` (8.3), leads to `into` from now on.
pub fn alias_merged(conn: &Connection, into: &Skill, alias: &str) -> anyhow::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO skill_aliases (skill_id, alias, scope_kind, scope_id, reason, created_at)
         VALUES (?1, ?2, ?3, ?4, 'merged', ?5)",
        params![into.id, alias, into.scope_kind, into.scope_id, now_ms()],
    )?;
    conn.execute(
        "DELETE FROM skill_aliases WHERE skill_id = ?1 AND id NOT IN
           (SELECT id FROM skill_aliases WHERE skill_id = ?1 ORDER BY id DESC LIMIT ?2)",
        params![into.id, ALIASES_MAX as i64],
    )?;
    Ok(())
}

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
pub(super) fn with_field(text: &str, key: &str, line: &str) -> anyhow::Result<String> {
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

/// Renames `skill` to `new` (7.8). The checks are those of every write (`check_writable`: the actor sees it, it
/// is not locked, not a link) and those of a new name: valid, not the name or an old name of a skill someone
/// could see together with this one. A repository's skill is not renamed here (nothing writes a repository),
/// and neither is the project's copy of one: the copy stands in for the skill of its name (7.7).
pub fn rename(core: &Core, actor: Actor, skill: &Skill, new: &str) -> anyhow::Result<Skill> {
    let new = new.trim();
    ensure!(
        skill.kind != Kind::Repo,
        "`{}` is a repository skill; rename it in the repository itself",
        skill.name
    );
    ensure!(
        skill.repo_hash.is_none(),
        "`{}` is this project's copy of its repository's skill and keeps that name",
        skill.name
    );
    let from = write::check_writable(skill, actor)?;
    ensure!(
        valid_name(new),
        "the name `{new}` must be lowercase letters, digits and hyphens, starting with a letter or digit, up to 64 characters"
    );
    ensure!(new != skill.name, "the skill is already named `{new}`");
    // A scan first, so a skill put there by hand is seen as the clash it is.
    sync(core)?;
    let all = core.db.with(|c| list(c))?;
    if let Some(o) = all.iter().find(|o| {
        o.id != skill.id && o.name == new && loadable(o) && overlap(o.scope(), skill.scope())
    }) {
        bail!(
            "the name `{new}` is used by a {} skill; take another name",
            o.kind.as_str()
        );
    }
    let taken: Option<String> = core.db.with(|c| {
        let mut st =
            c.prepare("SELECT skill_id FROM skill_aliases WHERE alias = ?1 AND skill_id <> ?2")?;
        let ids = st
            .query_map(params![new, skill.id], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(all
            .iter()
            .find(|o| ids.contains(&o.id) && overlap(o.scope(), skill.scope()))
            .map(|o| o.name.clone()))
    })?;
    if let Some(now) = taken {
        bail!(
            "`{new}` was the name of the skill `{now}` until it was renamed; take another name (the user can free the old one in Settings > Skills)"
        );
    }
    let to = from.with_file_name(new);
    ensure!(!to.exists(), "{} already exists", to.display());
    let text = std::fs::read_to_string(from.join(SKILL_FILE))
        .map_err(|e| anyhow!("cannot read {SKILL_FILE} of `{}`: {e}", skill.name))?;
    let next = with_name(&text, new)?;

    let group = format!("rename-{}-{}", skill.id, now_ms());
    let origin = Origin {
        group_id: Some(group.clone()),
        ..Origin::by(actor)
    };
    std::fs::rename(&from, &to)?;
    let moved = (|| {
        core.db.with(|c| {
            Ok(c.execute(
                "UPDATE skills SET dir = ?2 WHERE id = ?1",
                params![skill.id, dir_str(&to)],
            )?)
        })?;
        // The line is written under the old name, with the directory it leaves and the text it replaces: that
        // is what undoing it puts back.
        history::apply(
            core,
            skill,
            &Origin {
                moved_from: Some(skill.dir.clone()),
                ..origin.clone()
            },
            "renamed",
            SKILL_FILE,
            &to.join(SKILL_FILE),
            Some(&next),
            &format!("renamed {} to {new}", skill.name),
        )
    })();
    if let Err(e) = moved {
        let _ = std::fs::rename(&to, &from);
        core.db.with(|c| {
            Ok(c.execute(
                "UPDATE skills SET dir = ?2 WHERE id = ?1",
                params![skill.id, skill.dir],
            )?)
        })?;
        return Err(e);
    }
    core.db.with(|c| {
        c.execute(
            "UPDATE skills SET name = ?2 WHERE id = ?1",
            params![skill.id, new],
        )?;
        alias_swap(c, skill, new)
    })?;
    let renamed = write::changed(core, &to)?;

    let unfixed = fix_references(core, actor, &renamed, &skill.name, &origin)?;
    if let Err(e) = crate::tasks::skill_renamed(core, &renamed, &skill.name) {
        tracing::warn!(
            "skills: waiting tasks keep the old name `{}`: {e:#}",
            skill.name
        );
    }
    if !unfixed.is_empty() {
        core.db.with(|c| {
            Ok(c.execute(
                "UPDATE skill_events SET summary = ?3 WHERE skill_id = ?1 AND group_id = ?2 AND action = 'renamed'",
                params![
                    skill.id,
                    group,
                    format!(
                        "renamed {} to {new}; references not changed: {}",
                        skill.name,
                        unfixed.join(", ")
                    )
                ],
            )?)
        })?;
    }
    Ok(renamed)
}

/// Rewrites `old` to the new name in the `SKILL.md` and `references/*.md` of every other skill that could be
/// seen together with `renamed`, each as a write of its own (lock, links, the saved old text) in the rename's
/// group. Returns the places that name it and were left as they are: `skill` still finds the skill under the old
/// name, so they keep working.
fn fix_references(
    core: &Core,
    actor: Actor,
    renamed: &Skill,
    old: &str,
    origin: &Origin,
) -> anyhow::Result<Vec<String>> {
    let all = core.db.with(|c| list(c))?;
    let mut unfixed = Vec::new();
    for other in all
        .iter()
        .filter(|o| o.id != renamed.id && loadable(o) && overlap(o.scope(), renamed.scope()))
    {
        let dir = Path::new(&other.dir);
        let mut files = vec![SKILL_FILE.to_string()];
        files.extend(files_of(dir));
        for rel in files {
            let Ok(text) = std::fs::read_to_string(dir.join(&rel)) else {
                continue;
            };
            let Some(next) = replace_name(&text, old, &renamed.name) else {
                continue;
            };
            let fixed = (|| {
                let dir = write::check_writable(other, actor)?;
                let path = if rel == SKILL_FILE {
                    dir.join(SKILL_FILE)
                } else {
                    write::reference_in(&dir, &rel)?
                };
                write::check_not_link(&path)?;
                if rel == SKILL_FILE {
                    write::check_skill_text(other, &next, text.len())?;
                }
                history::apply(
                    core,
                    other,
                    origin,
                    "patched",
                    &rel,
                    &path,
                    Some(&next),
                    &format!("{old} is now {} in {rel}", renamed.name),
                )?;
                write::changed(core, Path::new(&other.dir))?;
                Ok::<_, anyhow::Error>(())
            })();
            if let Err(e) = fixed {
                tracing::info!("skills: `{}` keeps `{old}` in {rel}: {e:#}", other.name);
                unfixed.push(if rel == SKILL_FILE {
                    other.name.clone()
                } else {
                    format!("{}/{rel}", other.name)
                });
            }
        }
    }
    Ok(unfixed)
}
