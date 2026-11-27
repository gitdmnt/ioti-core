//! Using skills: the list the prompt carries (design-skills 5.1) and the `skill` tool's lookup and read (5.3), which
//! counts the reads.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use rusqlite::params;

use super::*;

/// One list line: a description is cut to this many characters.
pub const LIST_DESCRIPTION_CHARS: usize = 250;
/// What the list may take in all (about 1 % of a 200k-token window). Over it, the descriptions of the skills read
/// longest ago are cut to `SHORT_DESCRIPTION_CHARS`, then dropped; names always stay.
pub const LIST_BUDGET_CHARS: usize = 6_000;
const SHORT_DESCRIPTION_CHARS: usize = 80;
/// A file the `skill` tool returns is cut here (it goes into the conversation).
const FILE_MAX_BYTES: u64 = 256 * 1024;
const FILES_LISTED: usize = 50;

fn cut(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_string();
    }
    let mut s: String = text.chars().take(chars.saturating_sub(1)).collect();
    s.push('…');
    s
}

/// What `view`'s list holds: each listed skill's name and its description as one list line shows it (before the
/// budget cuts). The prompt's section and the mid-epoch notice (`notice`) are both made from this.
pub type Listing = BTreeMap<String, String>;

pub fn listing(skills: &[Skill], view: View) -> Listing {
    resolve(skills, view)
        .into_iter()
        .filter(Resolved::listed)
        .map(|r| {
            (
                r.skill.name.clone(),
                cut(&r.skill.description, LIST_DESCRIPTION_CHARS),
            )
        })
        .collect()
}

/// The prompt section for `view` (empty without a listed skill, so the section is skipped). Names come in order;
/// the same skills give the same text, so a frozen prefix is not disturbed by anything but a changed list.
pub fn list_section(skills: &[Skill], view: View) -> String {
    let mut entries: Vec<(&str, String, Option<i64>)> = resolve(skills, view)
        .into_iter()
        .filter(Resolved::listed)
        .map(|r| {
            (
                r.skill.name.as_str(),
                cut(&r.skill.description, LIST_DESCRIPTION_CHARS),
                r.skill.last_read_at,
            )
        })
        .collect();
    if entries.is_empty() {
        return String::new();
    }
    let size = |entries: &[(&str, String, Option<i64>)]| -> usize {
        entries
            .iter()
            .map(|(n, d, _)| n.chars().count() + d.chars().count() + 5)
            .sum()
    };
    if size(&entries) > LIST_BUDGET_CHARS {
        // The skills read longest ago give up their descriptions first (never read counts as longest ago).
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by_key(|&i| (entries[i].2.unwrap_or(i64::MIN), i));
        for &i in &order {
            if size(&entries) <= LIST_BUDGET_CHARS {
                break;
            }
            entries[i].1 = cut(&entries[i].1, SHORT_DESCRIPTION_CHARS);
        }
        for &i in &order {
            if size(&entries) <= LIST_BUDGET_CHARS {
                break;
            }
            entries[i].1.clear();
        }
    }
    let mut out = String::from(
        "# Skills\n\nA skill is a document on how to do one kind of work. When your task matches one, read it with \
         `skill` before you start.\n\n",
    );
    for (name, description, _) in entries {
        out.push_str("- ");
        out.push_str(name);
        if !description.is_empty() {
            out.push_str(": ");
            out.push_str(&description);
        }
        out.push('\n');
    }
    out
}

/// Every row, after a scan so a file the user just put down is in them (None: the table could not be read).
pub(super) fn scanned(core: &Core) -> Option<Vec<Skill>> {
    if let Err(e) = sync(core) {
        tracing::warn!("skills: scan failed: {e:#}");
    }
    core.db
        .with(|c| list(c))
        .inspect_err(|e| tracing::warn!("skills: cannot list: {e:#}"))
        .ok()
}

/// The prompt section for `view`, after a scan, and the listing it was made from (kept with the frozen prefix so
/// later changes can be told, `notice`).
pub fn render_section(core: &Core, view: View) -> (String, Listing) {
    let all = scanned(core).unwrap_or_default();
    (list_section(&all, view), listing(&all, view))
}

/// The skill `view` gets under `name`: the strongest of that name (4.2), disabled or not. Scans once more before
/// giving up, so a skill put down since the last scan is found. A name a skill had before leads to that skill.
pub fn find(core: &Core, view: View, name: &str) -> Result<Skill, String> {
    find_aliased(core, view, name).map(|(s, _)| s)
}

/// `find`, saying when `name` was an old name of the skill found (7.8): true = found through `skill_aliases`.
pub fn find_aliased(core: &Core, view: View, name: &str) -> Result<(Skill, bool), String> {
    let name = name.trim();
    for attempt in 0..2 {
        let all = core.db.with(|c| list(c)).map_err(|e| format!("{e:#}"))?;
        let found = resolve(&all, view)
            .into_iter()
            .find(|r| r.skill.name == name && r.shadowed_by.is_none())
            .map(|r| r.skill.clone());
        if let Some(s) = found {
            return Ok((s, false));
        }
        if attempt == 1 {
            // A real skill of that name wins; only then the names skills had before, the newest first.
            let old = core
                .db
                .with(|c| aliases_seen(c, &all, view))
                .map_err(|e| format!("{e:#}"))?;
            if let Some(a) = old.iter().find(|a| a.alias == name)
                && let Some(s) = all.iter().find(|s| s.id == a.skill_id)
            {
                return Ok((s.clone(), true));
            }
            let mut names: Vec<&str> = resolve(&all, view)
                .into_iter()
                .filter(Resolved::listed)
                .map(|r| r.skill.name.as_str())
                .collect();
            names.dedup();
            return Err(if names.is_empty() {
                format!("There is no skill `{name}` (no skills are available).")
            } else {
                format!(
                    "There is no skill `{name}`. Available: {}.",
                    names.join(", ")
                )
            });
        }
        sync(core).map_err(|e| format!("{e:#}"))?;
    }
    unreachable!()
}

/// The supporting files of a skill directory (relative paths, `SKILL.md` and dot entries left out), at most
/// `FILES_LISTED`. Links are not followed.
pub fn files_of(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(kind) = e.file_type() else { continue };
            if name.starts_with('.') || kind.is_symlink() || out.len() >= FILES_LISTED {
                continue;
            }
            let path = e.path();
            if kind.is_dir() && depth < 3 {
                walk(base, &path, depth + 1, out);
            } else if kind.is_file()
                && !(depth == 0 && name == SKILL_FILE)
                && let Ok(rel) = path.strip_prefix(base)
            {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, 0, &mut out);
    out
}

/// `rel` inside `dir`: relative, no `..`, and (links resolved) still inside.
pub fn inside(dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if rel.is_empty()
        || p.is_absolute()
        || p.components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(format!(
            "`{rel}` must be a path relative to the skill directory, without `..`."
        ));
    }
    let root =
        std::fs::canonicalize(dir).map_err(|e| format!("cannot open the skill directory: {e}"))?;
    let full = std::fs::canonicalize(root.join(p))
        .map_err(|_| format!("`{rel}` does not exist in the skill directory."))?;
    if !full.starts_with(&root) {
        return Err(format!("`{rel}` leads outside the skill directory."));
    }
    Ok(full)
}

/// What the `skill` tool returns: the body of `SKILL.md` (frontmatter off) with the directory and the other
/// files, or one supporting `file`. Counts the read. A task that works in a worktree reads its repository's
/// skills from that worktree (4.2); the project's copy of one, once there is one, is read in its place (7.7).
pub fn read(
    core: &Core,
    view: View,
    thread_id: Option<i64>,
    name: &str,
    file: Option<&str>,
) -> Result<String, String> {
    let tree = thread_id.and_then(|t| core.db.with(|c| thread_tree(c, t)).ok().flatten());
    read_in(core, view, thread_id, name, file, tree.as_ref())
}

/// `read` for a reader whose repository skills are those of `tree` (a task's worktree). A skill the worktree
/// does not have is read from the main checkout.
pub fn read_in(
    core: &Core,
    view: View,
    thread_id: Option<i64>,
    name: &str,
    file: Option<&str>,
    tree: Option<&Tree>,
) -> Result<String, String> {
    let (skill, aliased) = find_aliased(core, view, name)?;
    if skill.disabled {
        return Err(format!(
            "The skill `{}` is switched off by the user; it cannot be read.",
            skill.name
        ));
    }
    let dir = tree
        .and_then(|t| t.dir_of(&skill))
        .filter(|d| d.join(SKILL_FILE).is_file())
        .unwrap_or_else(|| PathBuf::from(&skill.dir));
    let (text, is_file) = match file.map(str::trim).filter(|f| !f.is_empty()) {
        Some(rel) => {
            let path = inside(&dir, rel)?;
            let meta = std::fs::metadata(&path).map_err(|e| format!("cannot read `{rel}`: {e}"))?;
            if !meta.is_file() {
                return Err(format!("`{rel}` is not a file."));
            }
            if meta.len() > FILE_MAX_BYTES {
                return Err(format!(
                    "`{rel}` is over {FILE_MAX_BYTES} bytes; read part of it with `bash`."
                ));
            }
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read `{rel}` as text: {e}"))?;
            (text, true)
        }
        None => {
            let raw = std::fs::read_to_string(dir.join(SKILL_FILE))
                .map_err(|e| format!("cannot read {SKILL_FILE} of `{}`: {e}", skill.name))?;
            let body = parse_frontmatter(&raw).map_or(raw.as_str(), |(_, b)| b);
            let mut out = format!("# Skill `{}`\nDirectory: {}\n", skill.name, dir.display());
            if aliased {
                out.push_str(&format!(
                    "`{}` is now `{}`: use the new name from here on.\n",
                    name.trim(),
                    skill.name
                ));
            }
            let files = files_of(&dir);
            if !files.is_empty() {
                out.push_str("Other files (read with `file`):\n");
                for f in files {
                    out.push_str(&format!("- {f}\n"));
                }
            }
            out.push('\n');
            out.push_str(body.trim_start_matches(['\r', '\n']));
            (out, false)
        }
    };
    if let Err(e) = record_read(core, &skill, view.bot, thread_id, is_file) {
        tracing::warn!("skills: cannot record a read: {e:#}");
    }
    Ok(text)
}

/// One more read: the counters, the history row, and a stale skill is active again (8.2).
pub fn record_read(
    core: &Core,
    skill: &Skill,
    bot_id: Option<i64>,
    thread_id: Option<i64>,
    is_file: bool,
) -> anyhow::Result<()> {
    let now = now_ms();
    core.db.with(|c| {
        c.execute(
            "UPDATE skills SET read_count = read_count + 1, last_read_at = ?2,
               state = CASE WHEN state = 'stale' THEN 'active' ELSE state END WHERE id = ?1",
            params![skill.id, now],
        )?;
        c.execute(
            "INSERT INTO skill_reads (ts, skill_id, thread_id, bot_id, is_file) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![now, skill.id, thread_id, bot_id, is_file],
        )?;
        Ok(())
    })
}

/// A row with what the settings screen shows of its name collisions.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    #[serde(flatten)]
    pub skill: Skill,
    /// A stronger skill of the same name hides this one from everyone it would reach.
    pub shadowed_by: Option<i64>,
    /// Stronger skills of the same name that hide this one only from the bots or projects they belong to
    /// (a bot's own skill over a global one).
    pub overridden_by: Vec<i64>,
    /// Days a task ran where the skill is seen since it was last read (8.2); filled in by the caller that asks
    /// for it (`skills_curate::idle_days`), None otherwise and for skills the clock does not run for.
    pub idle_days: Option<i64>,
    /// A project's copy of its repository's skill (`repo_hash`) whose source changed after it was copied: the
    /// copy still hides it (7.7).
    pub repo_changed: bool,
}

pub(super) fn loadable(s: &Skill) -> bool {
    s.problem.is_none() && s.missing_at.is_none() && s.state != "archived"
}

/// Every row, by name, with its collisions worked out (see `Entry`).
pub fn entries(skills: Vec<Skill>) -> Vec<Entry> {
    let stronger = |s: &Skill, o: &Skill| {
        loadable(s)
            && loadable(o)
            && o.id != s.id
            && o.name == s.name
            && (o.priority, o.id) < (s.priority, s.id)
            && o.priority < s.priority
    };
    skills
        .iter()
        .map(|s| {
            let shadowed_by = skills
                .iter()
                .filter(|o| stronger(s, o) && (o.scope() == Scope::All || o.scope() == s.scope()))
                .min_by_key(|o| o.priority)
                .map(|o| o.id);
            let overridden_by = if shadowed_by.is_none() && s.scope() == Scope::All {
                skills
                    .iter()
                    .filter(|o| stronger(s, o))
                    .map(|o| o.id)
                    .collect()
            } else {
                Vec::new()
            };
            let repo_changed = s.repo_hash.as_ref().is_some_and(|copied| {
                skills.iter().any(|o| {
                    o.kind == Kind::Repo
                        && o.scope() == s.scope()
                        && o.name == s.name
                        && loadable(o)
                        && o.hash != *copied
                })
            });
            Entry {
                repo_changed,
                skill: s.clone(),
                shadowed_by,
                overridden_by,
                idle_days: None,
            }
        })
        .collect()
}

/// What the settings screen shows of an opened skill: `SKILL.md` as it is and the other files. Not a read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Peek {
    pub text: String,
    pub files: Vec<String>,
    /// The names it had before, newest first (7.8); the user frees them here.
    pub aliases: Vec<String>,
}

pub fn peek(core: &Core, id: i64) -> anyhow::Result<Peek> {
    let skill = core
        .db
        .with(|c| get(c, id))?
        .ok_or_else(|| anyhow::anyhow!("no skill #{id}"))?;
    let dir = PathBuf::from(&skill.dir);
    let path = dir.join(SKILL_FILE);
    let len = std::fs::metadata(&path)?.len();
    anyhow::ensure!(
        len <= FILE_MAX_BYTES,
        "{SKILL_FILE} is over {FILE_MAX_BYTES} bytes"
    );
    Ok(Peek {
        text: std::fs::read_to_string(&path)?,
        files: files_of(&dir),
        aliases: core.db.with(|c| aliases_of(c, id))?,
    })
}

/// How much of the prompt one bot's skill list takes (10.1): characters of its section, against
/// `LIST_BUDGET_CHARS`. A task of a project adds that project's skills to its bot's.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListSize {
    pub bot_id: i64,
    pub chars: usize,
}

pub fn list_sizes(core: &Core) -> anyhow::Result<Vec<ListSize>> {
    let bots: Vec<i64> = core.db.with(|c| {
        let mut st = c.prepare("SELECT id FROM bots ORDER BY sort_order, id")?;
        let ids = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    })?;
    let all = core.db.with(|c| list(c))?;
    Ok(bots
        .into_iter()
        .map(|bot_id| ListSize {
            bot_id,
            chars: list_section(
                &all,
                View {
                    bot: Some(bot_id),
                    project: None,
                    ..Default::default()
                },
            )
            .chars()
            .count(),
        })
        .collect())
}
