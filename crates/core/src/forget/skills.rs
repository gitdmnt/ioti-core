//! Skills in the forget scope (design-skills 4.4, 7.5, SK-F1). Automatic skills (`skills-managed/`, `.archive/`
//! included), stashed skills (`skills-stash/`) and the saved old versions of every skill (`skill-versions/`) are
//! files made from conversations, and so are `skill_events.summary` and `skill_feedback.note`. A user's own live
//! skill is never changed here: only its saved versions and its lines in the tables.

use std::path::PathBuf;

use anyhow::ensure;

use super::*;
use crate::skills;

/// Directories under the data directory whose files the forget agent searches, reads and changes.
const ROOTS: &[&str] = &["skills-managed", "skills-stash", "skill-versions"];
/// Larger files are left out of the search (a skill file is a few KB).
const FILE_MAX_BYTES: u64 = 1 << 20;
const SEARCH_MAX_FILES: usize = 30;

/// Skills one job sees (`s` = a `skills` row; ?1 = bot id, NULL = all bots): the bot's own, its projects', and the
/// global ones, which every bot reads and writes.
const SKILL_SCOPE: &str = "(?1 IS NULL OR s.scope_kind = 'all' OR (s.scope_kind = 'bot' AND s.scope_id = ?1) \
     OR (s.scope_kind = 'project' AND s.scope_id IN (SELECT id FROM projects WHERE bot_id = ?1)))";

/// Lines made from conversations, as (table, column); each row has a `skill_id`. A table that does not exist yet
/// (`skill_feedback` before SK-R1) is skipped, so a new one only needs its line here. Rows are addressed by rowid.
const LINES: &[(&str, &str)] = &[("skill_events", "summary"), ("skill_feedback", "note")];

pub(super) fn line_column(table: &str) -> anyhow::Result<&'static str> {
    LINES
        .iter()
        .find(|(t, _)| *t == table)
        .map(|(_, col)| *col)
        .ok_or_else(|| anyhow!("table must be skill_events or skill_feedback"))
}

fn has_table(c: &Connection, table: &str) -> anyhow::Result<bool> {
    Ok(c.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

fn rel_of(data_dir: &Path, path: &Path) -> String {
    path.strip_prefix(data_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Every file under the roots, relative to the data directory; links are not followed.
fn files(data_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = ROOTS.iter().map(|r| data_dir.join(r)).collect();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => out.push(rel_of(data_dir, &e.path())),
                _ => {}
            }
        }
    }
    out.sort();
    out
}

/// Whose a file is, from its path: stashed skills and saved versions are filed by skill id; an automatic skill is
/// found by its directory, and its scope is in the path (`skills-managed/[.archive/]bot-<id>/<name>/...`).
struct Owner {
    skill: Option<i64>,
    scope: Option<(&'static str, i64)>,
}

fn owner(c: &Connection, data_dir: &Path, rel: &str) -> anyhow::Result<Owner> {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut o = Owner {
        skill: None,
        scope: None,
    };
    match parts.as_slice() {
        ["skills-stash" | "skill-versions", id, ..] => o.skill = id.parse().ok(),
        ["skills-managed", rest @ ..] => {
            let rest = rest.strip_prefix(&[".archive"][..]).unwrap_or(rest);
            o.scope = rest.first().and_then(|d| {
                let id = |p: &str| d.strip_prefix(p)?.parse::<i64>().ok();
                id("bot-")
                    .map(|i| ("bot", i))
                    .or_else(|| id("project-").map(|i| ("project", i)))
            });
            o.skill = c
                .query_row(
                    "SELECT id FROM skills WHERE substr(?1, 1, length(dir) + 1) = dir || '/' \
                     ORDER BY length(dir) DESC LIMIT 1",
                    [data_dir.join(rel).to_string_lossy()],
                    |r| r.get(0),
                )
                .optional()?;
        }
        _ => {}
    }
    Ok(o)
}

fn in_scope(c: &Connection, bot: Option<i64>, o: &Owner) -> anyhow::Result<bool> {
    let Some(bot) = bot else {
        return Ok(true);
    };
    if let Some(id) = o.skill
        && let Some(ok) = c
            .query_row(
                &format!("SELECT {SKILL_SCOPE} FROM skills s WHERE s.id = ?2"),
                params![bot, id],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
    {
        return Ok(ok);
    }
    Ok(match o.scope {
        Some(("bot", id)) => id == bot,
        Some((_, id)) => c
            .query_row(
                "SELECT 1 FROM projects WHERE id = ?1 AND bot_id = ?2",
                params![id, bot],
                |_| Ok(()),
            )
            .optional()?
            .is_some(),
        // ponytail: a file with no known owner (a skill row gone, curator copies later) is searched only by the
        // all-bots forget; a bot's forget cannot tell whether it is the bot's.
        None => false,
    })
}

/// A file the job may read and change: under a root, not reached through a link, in scope.
pub(super) fn check_file(
    c: &Connection,
    data_dir: &Path,
    bot: Option<i64>,
    rel: &str,
) -> anyhow::Result<PathBuf> {
    let rel = safe_rel(rel).map_err(|_| anyhow!("invalid skill file path"))?;
    let missing = || anyhow!("skill file {rel} not found");
    let root = rel.split('/').next().unwrap_or_default();
    if !ROOTS.contains(&root) {
        bail!("skill file paths start with skills-managed/, skills-stash/ or skill-versions/");
    }
    let path = data_dir.join(rel);
    let meta = std::fs::symlink_metadata(&path).map_err(|_| missing())?;
    ensure!(meta.is_file(), missing());
    let real = std::fs::canonicalize(&path)?;
    let base = std::fs::canonicalize(data_dir.join(root))?;
    ensure!(real.starts_with(base), missing());
    ensure!(in_scope(c, bot, &owner(c, data_dir, rel)?)?, missing());
    Ok(path)
}

/// The skill whose own `SKILL.md` this is (at its directory, or stashed), not a saved version.
fn current_skill_md(c: &Connection, data_dir: &Path, rel: &str) -> anyhow::Result<Option<i64>> {
    let parts: Vec<&str> = rel.split('/').collect();
    let id: Option<i64> = match parts.as_slice() {
        ["skills-stash", id, _, f] if *f == skills::SKILL_FILE => id.parse().ok(),
        ["skills-managed", .., f] if *f == skills::SKILL_FILE => {
            let dir = data_dir.join(rel);
            c.query_row(
                "SELECT id FROM skills WHERE dir = ?1",
                [dir.parent().unwrap_or(&dir).to_string_lossy()],
                |r| r.get(0),
            )
            .optional()?
        }
        _ => None,
    };
    Ok(match id {
        Some(id) => skills::get(c, id)?.map(|s| s.id),
        None => None,
    })
}

/// Where a skill keeps anything: its directory when it is automatic, its stash and its saved versions.
// ponytail: an archived automatic skill is found by `dir`; when SK-C1 keeps the archive place in its own column
// (`stash_dir`, 4.4), add it here and in `owner`.
fn skill_dirs(data_dir: &Path, s: &skills::Skill) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let dir = PathBuf::from(&s.dir);
    if s.kind == skills::Kind::Managed && dir.starts_with(skills::managed_dir(data_dir)) {
        out.push(dir);
    }
    out.push(skills::stash_dir(data_dir).join(s.id.to_string()));
    out.push(skills::versions_dir(data_dir).join(s.id.to_string()));
    out.retain(|d| d.exists());
    out
}

/// A skill `delete_skill` may remove: an automatic one, or a user's skill that is stashed (gone from its place).
pub(super) fn deletable(
    c: &Connection,
    data_dir: &Path,
    bot: Option<i64>,
    id: i64,
) -> anyhow::Result<skills::Skill> {
    let in_scope = c
        .query_row(
            &format!("SELECT 1 FROM skills s WHERE s.id = ?2 AND {SKILL_SCOPE}"),
            params![bot, id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let s = skills::get(c, id)?
        .filter(|_| in_scope)
        .ok_or_else(|| anyhow!("skill {id} not found"))?;
    let stashed =
        s.missing_at.is_some() && skills::stash_dir(data_dir).join(s.id.to_string()).is_dir();
    ensure!(
        s.kind == skills::Kind::Managed || stashed,
        "skill {id} is the user's own skill; forget changes only its saved versions (skill-versions/) and its history lines"
    );
    Ok(s)
}

/// A new text for a skill's own `SKILL.md` must still load as that skill.
pub(super) fn check_rewrite(
    c: &Connection,
    data_dir: &Path,
    rel: &str,
    text: &str,
) -> anyhow::Result<()> {
    let Some(id) = current_skill_md(c, data_dir, rel)? else {
        return Ok(());
    };
    let name = skills::get(c, id)?.map(|s| s.name).unwrap_or_default();
    let fm = skills::parse_frontmatter(text).map(|(fm, _)| fm);
    ensure!(
        fm.as_ref().is_some_and(
            |fm| fm.name.as_deref().map(str::trim) == Some(name.as_str())
                && !skills::listed_description(fm).is_empty()
        ),
        "{rel} is the skill's own file: keep the frontmatter (`---` block) with `name: {name}` and a description"
    );
    Ok(())
}

pub(super) fn check_delete_file(c: &Connection, data_dir: &Path, rel: &str) -> anyhow::Result<()> {
    ensure!(
        current_skill_md(c, data_dir, rel)?.is_none(),
        "{rel} is the skill's own SKILL.md: use delete_skill for the whole skill, or rewrite_skill_file"
    );
    Ok(())
}

/// The current text of one line in scope.
pub(super) fn line_text(
    c: &Connection,
    bot: Option<i64>,
    table: &str,
    id: i64,
) -> anyhow::Result<String> {
    let col = line_column(table)?;
    let missing = || anyhow!("{table} {id} not found");
    if !has_table(c, table)? {
        return Err(missing());
    }
    c.query_row(
        &format!(
            "SELECT x.{col} FROM {table} x JOIN skills s ON s.id = x.skill_id WHERE x.rowid = ?2 AND {SKILL_SCOPE}"
        ),
        params![bot, id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(missing)
}

pub(super) fn file_text(path: &Path) -> String {
    std::fs::read(path)
        .map(|b| clip(&String::from_utf8_lossy(&b), 4000))
        .unwrap_or_else(|_| "(file missing)".into())
}

pub(super) fn skill_text(data_dir: &Path, s: &skills::Skill) -> String {
    let dirs: Vec<String> = skill_dirs(data_dir, s)
        .iter()
        .map(|d| format!("{}/", rel_of(data_dir, d)))
        .collect();
    format!(
        "name: {}\ndescription: {}\nremoves: {}",
        s.name,
        s.description,
        if dirs.is_empty() {
            "(no files)".into()
        } else {
            dirs.join(", ")
        }
    )
}

/// `search_skills`: case-insensitive substring over skills a forget may remove, the lines in the tables, and the
/// files under the roots.
pub(super) fn search(
    c: &Connection,
    data_dir: &Path,
    bot: Option<i64>,
    query: &str,
) -> anyhow::Result<String> {
    ensure!(!query.trim().is_empty(), "empty query");
    let mut out = Vec::new();
    let mut st = c.prepare(&format!(
        "SELECT s.id FROM skills s WHERE {SKILL_SCOPE} AND \
         (instr(lower(s.name), lower(?2)) OR instr(lower(s.description), lower(?2))) ORDER BY s.id LIMIT 50"
    ))?;
    let ids = st
        .query_map(params![bot, query], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        if let Ok(s) = deletable(c, data_dir, bot, id) {
            out.push(format!(
                "skill {id} ({}{})\n{}",
                s.kind.as_str(),
                if s.missing_at.is_some() {
                    ", stashed"
                } else {
                    ""
                },
                skill_text(data_dir, &s)
            ));
        }
    }
    for (table, col) in LINES {
        if !has_table(c, table)? {
            continue;
        }
        let mut st = c.prepare(&format!(
            "SELECT x.rowid, s.id, s.name, x.{col} FROM {table} x JOIN skills s ON s.id = x.skill_id \
             WHERE {SKILL_SCOPE} AND instr(lower(x.{col}), lower(?2)) ORDER BY x.rowid LIMIT 20"
        ))?;
        let rows = st.query_map(params![bot, query], |r| {
            Ok(format!(
                "{table} {} (skill {} {}): {}",
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?
            ))
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    let needle = query.to_lowercase();
    let mut found = 0;
    for rel in files(data_dir) {
        if found == SEARCH_MAX_FILES {
            out.push(format!(
                "(more files match; stopped at {SEARCH_MAX_FILES}, narrow the query)"
            ));
            break;
        }
        let path = data_dir.join(&rel);
        if std::fs::metadata(&path).map_or(true, |m| m.len() > FILE_MAX_BYTES) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let hits: Vec<String> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| l.to_lowercase().contains(&needle))
            .map(|(n, l)| format!("  {}: {}", n + 1, clip(l, 200)))
            .collect();
        if hits.is_empty() || !in_scope(c, bot, &owner(c, data_dir, &rel)?)? {
            continue;
        }
        found += 1;
        let more = hits.len().saturating_sub(3);
        let mut entry = format!("skill file {rel}\n{}", hits[..hits.len().min(3)].join("\n"));
        if more > 0 {
            entry += &format!("\n  (+{more} more lines)");
        }
        out.push(entry);
    }
    Ok(if out.is_empty() {
        "no matches".into()
    } else {
        out.join("\n")
    })
}

/// What `apply` does to skill files once the transaction has committed.
#[derive(Default)]
pub(super) struct FileChanges {
    pub dirs: Vec<PathBuf>,
    /// New text, or None to delete the file.
    pub writes: Vec<(PathBuf, Option<String>)>,
}

/// Threads whose prompt may list skills of this scope (5.2): they start a new epoch.
fn listing_threads(
    c: &Connection,
    scope_kind: &str,
    scope_id: Option<i64>,
    threads: &mut BTreeSet<i64>,
) -> anyhow::Result<()> {
    let sql = match scope_kind {
        "bot" => "SELECT id FROM threads WHERE kind != 'forget' AND bot_id = ?1",
        "project" => "SELECT thread_id FROM tasks WHERE project_id = ?1",
        _ => "SELECT id FROM threads WHERE kind != 'forget' AND ?1 IS NULL",
    };
    let id = if scope_kind == "all" { None } else { scope_id };
    let mut st = c.prepare(sql)?;
    for t in st.query_map([id], |r| r.get::<_, i64>(0))? {
        threads.insert(t?);
    }
    Ok(())
}

/// The skill items of a plan, inside the apply transaction. Returns how many objects changed and the file work.
pub(super) fn apply_items(
    tx: &Connection,
    data_dir: &Path,
    items: &[PlanItem],
    threads: &mut BTreeSet<i64>,
) -> anyhow::Result<(i64, FileChanges)> {
    let mut changed = 0i64;
    let mut files = FileChanges::default();
    let feedback = has_table(tx, "skill_feedback")?;
    for item in items {
        let PlanItem::DeleteSkill { id, .. } = item else {
            continue;
        };
        let Some(s) = skills::get(tx, *id)? else {
            continue;
        };
        files.dirs.extend(skill_dirs(data_dir, &s));
        listing_threads(tx, &s.scope_kind, s.scope_id, threads)?;
        if feedback {
            tx.execute("DELETE FROM skill_feedback WHERE skill_id = ?1", [id])?;
        }
        // skill_events, skill_versions and skill_reads go with the row.
        changed += tx.execute("DELETE FROM skills WHERE id = ?1", [id])? as i64;
    }
    for item in items {
        match item {
            PlanItem::RewriteSkillLine {
                table, id, text, ..
            } => {
                let col = line_column(table)?;
                if has_table(tx, table)? {
                    changed += tx.execute(
                        &format!("UPDATE {table} SET {col} = ?2 WHERE rowid = ?1"),
                        params![id, text],
                    )? as i64;
                }
            }
            PlanItem::RewriteSkillFile { path, .. } | PlanItem::DeleteSkillFile { path, .. } => {
                let abs = data_dir.join(path);
                if files.dirs.iter().any(|d| abs.starts_with(d)) {
                    continue;
                }
                let new = match item {
                    PlanItem::RewriteSkillFile { text, .. } => {
                        if let Some(id) = current_skill_md(tx, data_dir, path)? {
                            let description = skills::parse_frontmatter(text)
                                .map(|(fm, _)| skills::listed_description(&fm))
                                .unwrap_or_default();
                            tx.execute(
                                "UPDATE skills SET description = ?2, hash = ?3 WHERE id = ?1",
                                params![id, description, skills::sha256_hex(text.as_bytes())],
                            )?;
                            if let Some(s) = skills::get(tx, id)? {
                                listing_threads(tx, &s.scope_kind, s.scope_id, threads)?;
                            }
                        }
                        Some(text.clone())
                    }
                    _ => None,
                };
                files.writes.push((abs, new));
                changed += 1;
            }
            _ => {}
        }
    }
    Ok((changed, files))
}

/// After the commit: removes and rewrites the files, then lets discovery see the result. Failures are logged
/// without the content; the verify pass finds what is left.
pub(super) fn apply_files(core: &Core, job_id: i64, files: &FileChanges) {
    if files.dirs.is_empty() && files.writes.is_empty() {
        return;
    }
    for dir in &files.dirs {
        if let Err(e) = std::fs::remove_dir_all(dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(job_id, "forget: failed to delete a skill directory");
        }
    }
    for (path, new) in &files.writes {
        let done = match new {
            Some(text) => {
                // Next to the file under a dot name (discovery skips those), then renamed over it.
                let tmp = path.with_file_name(format!(
                    ".forget-{}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
                let r = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path));
                if r.is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
                r
            }
            None => std::fs::remove_file(path),
        };
        if let Err(e) = done
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(job_id, "forget: failed to change a skill file");
        }
    }
    if let Err(e) = skills::sync(core) {
        tracing::warn!(job_id, "forget: skill rescan failed: {e:#}");
    }
}
