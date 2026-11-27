//! OWNER: Skills. Skill discovery (design-skills 4, SK-S1): finds `<name>/SKILL.md` in the 4.2 locations, reads
//! the Agent Skills frontmatter, sanitises descriptions, keeps the `skills` table in step with the filesystem
//! (carrying a lock over when a skill directory moves, 7.4) and resolves name collisions for one bot or task.
//! Discovery itself is read-only towards skill directories; `read` (the prompt list and the `skill` tool) and
//! `write` (the one write path, with `rename` for a change of name, 7.8) are the submodules that use and change
//! them; `judge` decides from numbers whether a finished task turn goes to the skill review (6.2, 6.3); `notice`
//! tells a running conversation what changed in its frozen list.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::scopes::ScopeRef;
use crate::{Core, now_ms};

/// Setting: external skill directories read (JSON array of paths, `~` allowed). Unset = `EXTERNAL_DIRS_DEFAULT`.
pub const EXTERNAL_DIRS_KEY: &str = "skills_external_dirs";
pub const EXTERNAL_DIRS_DEFAULT: &[&str] = &["~/.claude/skills", "~/.agents/skills"];
/// External directories the settings screen offers (4.2); the last two only when the user adds them.
pub const EXTERNAL_DIRS_KNOWN: &[&str] = &[
    "~/.claude/skills",
    "~/.agents/skills",
    "~/.omp/agent/skills",
    "~/.codex/skills",
];
/// Setting: lock external skills when first found (7.4). Default false.
pub const LOCK_NEW_EXTERNAL_KEY: &str = "skills_lock_new_external";
/// Skill directories inside a project repository, strongest first.
pub const REPO_DIRS: &[&str] = &[".agents/skills", ".claude/skills", ".omp/skills"];
pub const SKILL_FILE: &str = "SKILL.md";
/// Agent Skills limit on `description`; longer ones are cut, not refused.
pub const DESCRIPTION_MAX_CHARS: usize = 1_024;
/// A larger `SKILL.md` is not read (it would not fit a prompt anyway).
const READ_MAX_BYTES: u64 = 1 << 20;

/// Where a skill comes from, strongest first (4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Repo,
    Bot,
    Shared,
    External,
    Managed,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Repo => "repo",
            Kind::Bot => "bot",
            Kind::Shared => "shared",
            Kind::External => "external",
            Kind::Managed => "managed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "repo" => Kind::Repo,
            "bot" => Kind::Bot,
            "shared" => Kind::Shared,
            "external" => Kind::External,
            "managed" => Kind::Managed,
            _ => return None,
        })
    }

    fn rank(self) -> i64 {
        match self {
            Kind::Repo => 1,
            Kind::Bot => 2,
            Kind::Shared => 3,
            Kind::External => 4,
            Kind::Managed => 5,
        }
    }
}

/// Who sees a skill: the three scope kinds skills have (design-crate-split 5.3). ponytail: an enum over
/// `scopes::ScopeRef` while the app builds a `View` of a bot and a project; S8 makes both scope lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Project(i64),
    Bot(i64),
    All,
}

impl Scope {
    pub fn as_ref(self) -> ScopeRef {
        match self {
            Scope::Project(id) => crate::projects::scope(id),
            Scope::Bot(id) => crate::bots::scope(id),
            Scope::All => ScopeRef::ALL,
        }
    }

    fn columns(self) -> (&'static str, i64) {
        let s = self.as_ref();
        (s.kind, s.id)
    }

    pub(crate) fn from_columns(kind: &str, id: i64) -> Self {
        match kind {
            crate::projects::KIND => Scope::Project(id),
            crate::bots::KIND => Scope::Bot(id),
            _ => Scope::All,
        }
    }
}

pub fn shared_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skills")
}

pub fn bot_dir(data_dir: &Path, bot_id: i64) -> PathBuf {
    data_dir
        .join("bots")
        .join(bot_id.to_string())
        .join("skills")
}

pub fn managed_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("skills-managed")
}

// ---------------------------------------------------------------------------------------------------------------
// SKILL.md

/// The frontmatter fields discovery uses; other keys are ignored and the file is left as it is (4.1).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Frontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub when_to_use: Option<String>,
    /// `hide: true` (omp) or `disable-model-invocation: true` (Claude Code): readable by name, not listed.
    pub hide: bool,
}

/// Frontmatter and body of a `SKILL.md`; None without a `---` block. Reads the top-level scalars of the YAML
/// subset skill files use (plain, quoted, `|` and `>` block scalars); nested values are skipped.
pub fn parse_frontmatter(text: &str) -> Option<(Frontmatter, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut offset = first.len();
    let mut block = Vec::new();
    let mut closed = false;
    for line in lines {
        offset += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        if line == "---" || line == "..." {
            closed = true;
            break;
        }
        block.push(line);
    }
    if !closed {
        return None;
    }
    let mut fm = Frontmatter::default();
    for (key, value) in yaml_scalars(&block) {
        match key.as_str() {
            "name" => fm.name = Some(value),
            "description" => fm.description = Some(value),
            "when_to_use" | "when-to-use" => fm.when_to_use = Some(value),
            "hide" | "disable-model-invocation" => fm.hide |= truthy(&value),
            _ => {}
        }
    }
    Some((fm, &text[offset..]))
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on"
    )
}

/// Top-level `key: value` pairs; a value runs on over the indented (and blank) lines after it.
fn yaml_scalars(lines: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.trim().is_empty() || line.starts_with([' ', '\t', '#', '-']) {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let start = i;
        while i < lines.len() && (lines[i].trim().is_empty() || lines[i].starts_with([' ', '\t'])) {
            i += 1;
        }
        out.push((
            key.trim().trim_matches(['"', '\'']).to_string(),
            yaml_value(rest.trim(), &lines[start..i]),
        ));
    }
    out
}

fn yaml_value(first: &str, more: &[&str]) -> String {
    match first.chars().next() {
        Some(c @ ('|' | '>')) => {
            let indent = more
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.len() - l.trim_start().len())
                .min()
                .unwrap_or(0);
            let lines: Vec<&str> = more
                .iter()
                .map(|l| l.get(indent..).unwrap_or("").trim_end())
                .collect();
            let joined = if c == '|' {
                lines.join("\n")
            } else {
                // Folded: a line break becomes a space, a blank line a newline.
                let mut s = String::new();
                for l in lines {
                    if l.is_empty() {
                        s.push('\n');
                    } else {
                        if !s.is_empty() && !s.ends_with('\n') {
                            s.push(' ');
                        }
                        s.push_str(l);
                    }
                }
                s
            };
            joined.trim_matches('\n').to_string()
        }
        Some(q @ ('"' | '\'')) => {
            let mut s = first.to_string();
            for l in more {
                s.push(' ');
                s.push_str(l.trim());
            }
            unquote(&s[1..], q)
        }
        _ => {
            let mut s = first.to_string();
            for l in more {
                let l = l.trim();
                if !l.is_empty() {
                    if !s.is_empty() {
                        s.push(' ');
                    }
                    s.push_str(l);
                }
            }
            match s.find(" #") {
                Some(at) => s[..at].trim_end().to_string(),
                None => s,
            }
        }
    }
}

/// Text up to the closing quote; `''` in single quotes and backslash escapes in double quotes.
fn unquote(s: &str, quote: char) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == quote {
            if quote == '\'' && chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
                continue;
            }
            break;
        }
        if c == '\\' && quote == '"' {
            let Some(e) = chars.next() else { break };
            let hex = |n: usize, chars: &mut std::iter::Peekable<std::str::Chars>| {
                let h: String = (0..n).filter_map(|_| chars.next()).collect();
                u32::from_str_radix(&h, 16).ok().and_then(char::from_u32)
            };
            match e {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '0' => out.push('\0'),
                'x' => out.extend(hex(2, &mut chars)),
                'u' => out.extend(hex(4, &mut chars)),
                'U' => out.extend(hex(8, &mut chars)),
                other => out.push(other),
            }
            continue;
        }
        out.push(c);
    }
    out
}

static CONTROL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").unwrap());
static TILDES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~{2,}").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

/// One prompt-safe line (4.3 rule 6, omp `sanitizeManagedDescription`): control and format characters become
/// spaces, angle brackets and backticks go, `~~~` fences shrink to `~`, whitespace collapses.
pub fn sanitize_description(raw: &str) -> String {
    let s = CONTROL.replace_all(raw, " ");
    let s = s.replace(['<', '>', '`'], "");
    let s = TILDES.replace_all(&s, "~");
    SPACES.replace_all(&s, " ").trim().to_string()
}

/// `^[a-z0-9][a-z0-9-]{0,63}$` (4.3 rule 2).
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// Scanning

/// A directory whose subdirectories are skills.
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub kind: Kind,
    pub scope: Scope,
    pub dir: PathBuf,
    /// Lower wins a name collision: the 4.2 order, then the root's place within its kind.
    pub priority: i64,
}

/// One `SKILL.md` as found on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub kind: Kind,
    pub scope: Scope,
    pub name: String,
    pub dir: PathBuf,
    pub description: String,
    pub hash: String,
    pub hide: bool,
    /// Why it cannot load; such a skill gets a row (the settings screen warns) but is never listed or read.
    pub problem: Option<String>,
    pub priority: i64,
}

fn priority(kind: Kind, sub: i64) -> i64 {
    kind.rank() * 1_000 + sub
}

/// The skill directories of one repository checkout (a project's main checkout or a task's worktree).
pub fn repo_roots(project_id: i64, repo: &Path) -> Vec<Root> {
    REPO_DIRS
        .iter()
        .enumerate()
        .map(|(i, d)| Root {
            kind: Kind::Repo,
            scope: Scope::Project(project_id),
            dir: repo.join(d),
            priority: priority(Kind::Repo, i as i64),
        })
        .collect()
}

/// `~` and `~/x` against `home`; None for a path that stays relative.
fn expand(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    let p = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            home?.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    };
    p.is_absolute().then_some(p)
}

/// Numbered subdirectories `<prefix><id>` of `dir` (bot workspaces, managed scopes).
fn numbered(dir: &Path, prefix: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix(prefix)?.parse().ok())
        .collect();
    ids.sort_unstable();
    ids
}

/// Every 4.2 location, strongest first. `projects` are (id, main checkout); `external` as in the setting.
pub fn roots(
    data_dir: &Path,
    home: Option<&Path>,
    external: &[String],
    projects: &[(i64, PathBuf)],
) -> Vec<Root> {
    let mut out = base_roots(data_dir, home, external);
    out.extend(project_roots(data_dir, projects));
    out.extend(bot_roots(data_dir));
    out.sort_by_key(|r| r.priority);
    out
}

/// The skill directories of the projects (`projects`: id, main checkout) and their managed skills (the project
/// scope kind's, `projects::ProjectScope`).
pub fn project_roots(data_dir: &Path, projects: &[(i64, PathBuf)]) -> Vec<Root> {
    let mut out = Vec::new();
    for (id, path) in projects {
        out.extend(repo_roots(*id, path));
    }
    let managed = managed_dir(data_dir);
    for id in numbered(&managed, "project-") {
        out.push(Root {
            kind: Kind::Managed,
            scope: Scope::Project(id),
            dir: managed.join(format!("project-{id}")),
            priority: priority(Kind::Managed, 0),
        });
    }
    out
}

/// The bots' skill directories and their managed skills (the bot scope kind's, `bots::BotScope`).
pub fn bot_roots(data_dir: &Path) -> Vec<Root> {
    let mut out = Vec::new();
    for id in numbered(&data_dir.join("bots"), "") {
        out.push(Root {
            kind: Kind::Bot,
            scope: Scope::Bot(id),
            dir: bot_dir(data_dir, id),
            priority: priority(Kind::Bot, 0),
        });
    }
    let managed = managed_dir(data_dir);
    for id in numbered(&managed, "bot-") {
        out.push(Root {
            kind: Kind::Managed,
            scope: Scope::Bot(id),
            dir: managed.join(format!("bot-{id}")),
            priority: priority(Kind::Managed, 1),
        });
    }
    out
}

/// core's own locations: the global directory and the external ones.
fn base_roots(data_dir: &Path, home: Option<&Path>, external: &[String]) -> Vec<Root> {
    let mut out = Vec::new();
    out.push(Root {
        kind: Kind::Shared,
        scope: Scope::All,
        dir: shared_dir(data_dir),
        priority: priority(Kind::Shared, 0),
    });
    for (i, dir) in external.iter().filter_map(|d| expand(d, home)).enumerate() {
        out.push(Root {
            kind: Kind::External,
            scope: Scope::All,
            dir,
            priority: priority(Kind::External, i as i64),
        });
    }
    out
}

/// Skills under `roots`, strongest root first, each root's entries by name. A `SKILL.md` reached twice (a
/// symlink between two roots) counts once, for the stronger root. Dot entries are skipped, and so is
/// `~/.claude/skills/synced` (Claude Code's claude.ai sync, 4.2).
pub fn scan(roots: &[Root]) -> Vec<Found> {
    let mut roots: Vec<&Root> = roots.iter().collect();
    roots.sort_by_key(|r| r.priority);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        let entries = match std::fs::read_dir(&root.dir) {
            Ok(rd) => rd,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(dir = %root.dir.display(), "skills: cannot read directory: {e}");
                }
                continue;
            }
        };
        let skip_synced = root.kind == Kind::External && root.dir.ends_with(".claude/skills");
        let mut names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
        names.sort();
        for entry in names {
            let entry_name = entry.to_string_lossy();
            if entry_name.starts_with('.') || (skip_synced && entry_name == "synced") {
                continue;
            }
            let dir = root.dir.join(&entry);
            let file = dir.join(SKILL_FILE);
            if !dir.is_dir() {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&file) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if !seen.insert(std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone())) {
                continue;
            }
            out.push(load(root, dir, &entry_name, meta.len()));
        }
    }
    out
}

fn load(root: &Root, dir: PathBuf, dir_name: &str, len: u64) -> Found {
    let mut found = Found {
        kind: root.kind,
        scope: root.scope,
        name: dir_name.to_string(),
        dir,
        description: String::new(),
        hash: String::new(),
        hide: false,
        problem: None,
        priority: root.priority,
    };
    if len > READ_MAX_BYTES {
        found.problem = Some(format!("{SKILL_FILE} is over {READ_MAX_BYTES} bytes"));
        return found;
    }
    let bytes = match std::fs::read(found.dir.join(SKILL_FILE)) {
        Ok(b) => b,
        Err(e) => {
            found.problem = Some(format!("cannot read {SKILL_FILE}: {e}"));
            return found;
        }
    };
    found.hash = sha256_hex(&bytes);
    let Ok(text) = std::str::from_utf8(&bytes) else {
        found.problem = Some(format!("{SKILL_FILE} is not UTF-8"));
        return found;
    };
    let Some((fm, _body)) = parse_frontmatter(text) else {
        found.problem = Some("no frontmatter".into());
        return found;
    };
    if let Some(name) = fm.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        found.name = name.to_string();
    }
    found.description = listed_description(&fm);
    found.hide = fm.hide;
    found.problem = if !valid_name(&found.name) {
        Some("name must be lowercase letters, digits and hyphens, up to 64".into())
    } else if root.kind == Kind::Managed && found.name != dir_name {
        // Managed skills are written by the harness under their name; a mismatch was placed by hand.
        Some("name does not match the directory".into())
    } else if found.description.is_empty() {
        Some("no description".into())
    } else {
        None
    };
    found
}

/// What the list shows for a skill: `description` with `when_to_use` after it, sanitised and cut (4.1, 4.3 rule 6).
pub fn listed_description(fm: &Frontmatter) -> String {
    let mut description = fm.description.clone().unwrap_or_default();
    if let Some(when) = fm.when_to_use.as_ref().filter(|w| !w.trim().is_empty()) {
        description.push(' ');
        description.push_str(when);
    }
    sanitize_description(&description)
        .chars()
        .take(DESCRIPTION_MAX_CHARS)
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// The `skills` table

/// What one sync changed, by row id.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct SyncReport {
    pub added: Vec<i64>,
    /// `SKILL.md` changed in place (hash, description or problem).
    pub changed: Vec<i64>,
    /// Row followed its skill to a new directory (7.4).
    pub moved: Vec<i64>,
    /// Found again at its own directory after being missing.
    pub returned: Vec<i64>,
    /// No longer found; the row stays with `missing_at` set.
    pub missing: Vec<i64>,
}

/// Serialises syncs: each scans outside the DB lock, and two interleaved ones could apply an older scan last.
static SYNC: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Scans every location and brings the table in line (`~` is `core.home`).
pub fn sync(core: &Core) -> anyhow::Result<SyncReport> {
    sync_with_home(core, core.home.as_deref())
}

/// At start: makes the global skills directory (the user drops skills there; a missing one reads as "no global
/// skills" and nobody would know where to put them) and syncs. Neither failing stops the app.
pub fn init(core: &Core) {
    if let Err(e) = std::fs::create_dir_all(shared_dir(&core.data_dir)) {
        tracing::warn!("skills: cannot create the global skills directory: {e}");
    }
    if let Err(e) = sync(core) {
        tracing::warn!("skills: first scan failed: {e:#}");
    }
}

pub fn sync_with_home(core: &Core, home: Option<&Path>) -> anyhow::Result<SyncReport> {
    let _guard = SYNC.lock().unwrap_or_else(|e| e.into_inner());
    let external = external_dirs(core)?;
    let lock_new = lock_new_external(core)?;
    let mut roots = base_roots(&core.data_dir, home, &external);
    for kind in core.scopes.list() {
        roots.extend(kind.skill_roots(core)?);
    }
    let found = scan(&roots);
    core.db.with(|c| {
        let tx = c.transaction()?;
        let report = apply(&tx, &found, now_ms(), lock_new)?;
        tx.commit()?;
        Ok(report)
    })
}

/// The external directories read (the setting, or `EXTERNAL_DIRS_DEFAULT`), as written (`~` kept).
pub fn external_dirs(core: &Core) -> anyhow::Result<Vec<String>> {
    Ok(core.db.setting(EXTERNAL_DIRS_KEY)?.unwrap_or_else(|| {
        EXTERNAL_DIRS_DEFAULT
            .iter()
            .map(|s| s.to_string())
            .collect()
    }))
}

/// One external directory the settings screen offers (10.1): a known one or one in the setting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExternalDir {
    pub path: String,
    pub on: bool,
    pub exists: bool,
}

/// `EXTERNAL_DIRS_KNOWN`, then any other directory of the setting, each with whether it is read.
pub fn external_dir_choices(core: &Core) -> anyhow::Result<Vec<ExternalDir>> {
    let on = external_dirs(core)?;
    let mut paths: Vec<String> = EXTERNAL_DIRS_KNOWN.iter().map(|s| s.to_string()).collect();
    paths.extend(
        on.iter()
            .filter(|p| !paths.contains(p))
            .cloned()
            .collect::<Vec<_>>(),
    );
    Ok(paths
        .into_iter()
        .map(|path| ExternalDir {
            on: on.contains(&path),
            exists: expand(&path, core.home.as_deref()).is_some_and(|p| p.is_dir()),
            path,
        })
        .collect())
}

/// Reads `path` from now on, or stops (its skills' rows stay, marked missing, and keep their switches and lock
/// for when it is turned on again). Rescans.
pub fn set_external_dir(core: &Core, path: &str, on: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        expand(path, core.home.as_deref()).is_some(),
        "`{path}` is not an absolute path"
    );
    let mut dirs = external_dirs(core)?;
    dirs.retain(|d| d != path);
    if on {
        dirs.push(path.to_string());
        // The order is the collision order within external skills (4.2): the known ones in their order first.
        let rank = |d: &String| {
            EXTERNAL_DIRS_KNOWN
                .iter()
                .position(|k| k == d)
                .unwrap_or(EXTERNAL_DIRS_KNOWN.len())
        };
        dirs.sort_by_key(rank);
    }
    core.db.set_setting(EXTERNAL_DIRS_KEY, &dirs)?;
    sync(core)?;
    Ok(())
}

/// The setting "lock external skills when first found" (7.4).
pub fn lock_new_external(core: &Core) -> anyhow::Result<bool> {
    Ok(core.db.setting(LOCK_NEW_EXTERNAL_KEY)?.unwrap_or(false))
}

struct Known {
    id: i64,
    name: String,
    hash: String,
    description: String,
    problem: Option<String>,
    missing_at: Option<i64>,
    archived: bool,
}

/// Matches `found` (one full scan) against the rows. A row whose directory is gone first tries to follow a newly
/// found skill with the same name and `SKILL.md` hash (lock, switches and counts move with it, 7.4); otherwise
/// it is marked missing and kept, so the lock comes back if the skill returns to that path.
pub fn apply(
    conn: &Connection,
    found: &[Found],
    now: i64,
    lock_new_external: bool,
) -> anyhow::Result<SyncReport> {
    let mut known: HashMap<(String, String), Known> = HashMap::new();
    {
        let mut st = conn.prepare(
            "SELECT id, kind, dir, name, hash, description, problem, missing_at, state FROM skills",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                Known {
                    id: r.get(0)?,
                    name: r.get(3)?,
                    hash: r.get(4)?,
                    description: r.get(5)?,
                    problem: r.get(6)?,
                    missing_at: r.get(7)?,
                    archived: r.get::<_, String>(8)? == "archived",
                },
            ))
        })?;
        for row in rows {
            let (key, k) = row?;
            known.insert(key, k);
        }
    }
    let mut report = SyncReport::default();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut new: Vec<&Found> = Vec::new();
    for f in found {
        let key = (f.kind.as_str().to_string(), dir_str(&f.dir));
        match known.get(&key) {
            // Archiving moves the directory (8.2), so a skill back at an archived row's path was put there by
            // hand; the row stays archived until the user restores it.
            Some(k) if k.archived => {
                seen.insert(k.id);
            }
            Some(k) => {
                seen.insert(k.id);
                update(conn, k.id, f)?;
                if k.missing_at.is_some() {
                    report.returned.push(k.id);
                } else if k.hash != f.hash
                    || k.description != f.description
                    || k.problem != f.problem
                {
                    report.changed.push(k.id);
                }
            }
            None => new.push(f),
        }
    }
    // Rows whose directory was not found this time, most recently seen first.
    let mut gone: Vec<&Known> = known
        .values()
        .filter(|k| !k.archived && !seen.contains(&k.id))
        .collect();
    gone.sort_by_key(|k| (k.missing_at.unwrap_or(i64::MAX), k.id));
    gone.reverse();
    for f in new {
        let follows = (f.problem.is_none() && !f.hash.is_empty())
            .then(|| {
                gone.iter()
                    .position(|k| k.problem.is_none() && k.name == f.name && k.hash == f.hash)
            })
            .flatten();
        if let Some(at) = follows {
            let k = gone.remove(at);
            conn.execute(
                "UPDATE skills SET kind = ?2, dir = ?3 WHERE id = ?1",
                params![k.id, f.kind.as_str(), dir_str(&f.dir)],
            )?;
            update(conn, k.id, f)?;
            report.moved.push(k.id);
        } else {
            let (scope_kind, scope_id) = f.scope.columns();
            conn.execute(
                "INSERT INTO skills (kind, scope_kind, scope_id, name, dir, description, hash, priority, hide,
                   problem, locked, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    f.kind.as_str(),
                    scope_kind,
                    scope_id,
                    f.name,
                    dir_str(&f.dir),
                    f.description,
                    f.hash,
                    f.priority,
                    f.hide,
                    f.problem,
                    lock_new_external && f.kind == Kind::External,
                    now
                ],
            )?;
            report.added.push(conn.last_insert_rowid());
        }
    }
    for k in gone {
        if k.missing_at.is_none() {
            conn.execute(
                "UPDATE skills SET missing_at = ?2 WHERE id = ?1",
                params![k.id, now],
            )?;
            report.missing.push(k.id);
        }
    }
    report.missing.sort_unstable();
    Ok(report)
}

fn update(conn: &Connection, id: i64, f: &Found) -> rusqlite::Result<usize> {
    let (scope_kind, scope_id) = f.scope.columns();
    conn.execute(
        "UPDATE skills SET scope_kind = ?2, scope_id = ?3, name = ?4, description = ?5, hash = ?6,
           priority = CASE WHEN repo_hash IS NULL THEN ?7 ELSE -1 END, hide = ?8, problem = ?9, missing_at = NULL
         WHERE id = ?1",
        params![
            id,
            scope_kind,
            scope_id,
            f.name,
            f.description,
            f.hash,
            f.priority,
            f.hide,
            f.problem
        ],
    )
}

fn dir_str(dir: &Path) -> String {
    dir.to_string_lossy().into_owned()
}

/// One `skills` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Skill {
    pub id: i64,
    pub kind: Kind,
    pub scope_kind: String,
    /// 0 for `all`.
    pub scope_id: i64,
    pub name: String,
    pub dir: String,
    pub description: String,
    pub hash: String,
    pub priority: i64,
    pub hide: bool,
    pub problem: Option<String>,
    pub missing_at: Option<i64>,
    pub state: String,
    pub pinned: bool,
    pub disabled: bool,
    pub locked: bool,
    pub created_at: i64,
    /// The work it came from (`task` and the task's id, the app's label); None for one found on disk.
    pub created_by_kind: Option<String>,
    pub created_by_id: Option<i64>,
    pub updated_at: Option<i64>,
    pub patch_count: i64,
    pub read_count: i64,
    pub last_read_at: Option<i64>,
    pub merged_into: Option<i64>,
    pub archived_at: Option<i64>,
    pub archive_reason: Option<String>,
    /// Archived: where the directory was, so restoring puts it back there (8.4). `dir` is where it is now.
    pub origin_dir: Option<String>,
    pub stash_dir: Option<String>,
    /// The project's copy of its repository's skill of this name, which it outranks (7.7): that skill's hash
    /// when it was copied.
    pub repo_hash: Option<String>,
}

impl Skill {
    pub fn scope(&self) -> Scope {
        Scope::from_columns(&self.scope_kind, self.scope_id)
    }

    fn from_row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        let kind: String = r.get("kind")?;
        Ok(Self {
            id: r.get("id")?,
            kind: Kind::parse(&kind).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    format!("skill kind {kind}").into(),
                )
            })?,
            scope_kind: r.get("scope_kind")?,
            scope_id: r.get("scope_id")?,
            name: r.get("name")?,
            dir: r.get("dir")?,
            description: r.get("description")?,
            hash: r.get("hash")?,
            priority: r.get("priority")?,
            hide: r.get("hide")?,
            problem: r.get("problem")?,
            missing_at: r.get("missing_at")?,
            state: r.get("state")?,
            pinned: r.get("pinned")?,
            disabled: r.get("disabled")?,
            locked: r.get("locked")?,
            created_at: r.get("created_at")?,
            created_by_kind: r.get("created_by_kind")?,
            created_by_id: r.get("created_by_id")?,
            updated_at: r.get("updated_at")?,
            patch_count: r.get("patch_count")?,
            read_count: r.get("read_count")?,
            last_read_at: r.get("last_read_at")?,
            merged_into: r.get("merged_into")?,
            archived_at: r.get("archived_at")?,
            archive_reason: r.get("archive_reason")?,
            origin_dir: r.get("origin_dir")?,
            stash_dir: r.get("stash_dir")?,
            repo_hash: r.get("repo_hash")?,
        })
    }
}

/// Every row (missing, broken and archived included), by name then priority.
pub fn list(conn: &Connection) -> anyhow::Result<Vec<Skill>> {
    let mut st = conn.prepare("SELECT * FROM skills ORDER BY name, priority, dir")?;
    let rows = st
        .query_map([], Skill::from_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn get(conn: &Connection, id: i64) -> anyhow::Result<Option<Skill>> {
    Ok(conn
        .query_row("SELECT * FROM skills WHERE id = ?1", [id], Skill::from_row)
        .optional()?)
}

/// Whose skills a resolution is for: a main bot (`project` None, 5.2) or a task of that bot in a project.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub bot: Option<i64>,
    pub project: Option<i64>,
}

impl View {
    /// The skills `turn` sees (`scopes::visible` for `Use::Skills`): its bot's, and its task's project's.
    pub fn of_turn(core: &Core, turn: &crate::tools::Turn<'_>) -> anyhow::Result<View> {
        let mut view = View::default();
        for (s, _) in crate::scopes::visible(core, turn, crate::scopes::Use::Skills)? {
            match Scope::from_columns(s.kind, s.id) {
                Scope::Bot(id) => view.bot = Some(id),
                Scope::Project(id) => view.project = Some(id),
                Scope::All => {}
            }
        }
        Ok(view)
    }
}

/// A skill the view sees, and the stronger skill of the same name it loses to.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved<'a> {
    pub skill: &'a Skill,
    pub shadowed_by: Option<i64>,
}

impl Resolved<'_> {
    /// Goes into the prompt's skill list: wins its name, not disabled, not hidden by frontmatter.
    pub fn listed(&self) -> bool {
        self.shadowed_by.is_none() && !self.skill.disabled && !self.skill.hide
    }
}

pub(crate) fn in_view(s: &Skill, view: View) -> bool {
    match s.scope() {
        Scope::All => true,
        Scope::Project(id) => view.project == Some(id),
        Scope::Bot(id) => view.bot == Some(id),
    }
}

/// The loadable skills `view` sees (present, no problem, not archived), by name. Within a name the strongest
/// wins (4.2: repo, bot, shared, external, managed, so a user's skill beats a managed one; a project's copy of
/// its repository's skill beats them all, 7.7) and the rest are shadowed. A disabled or hidden skill still holds its name: switching off a user skill does not bring a
/// same-named managed one into the list.
pub fn resolve(skills: &[Skill], view: View) -> Vec<Resolved<'_>> {
    let mut visible: Vec<&Skill> = skills
        .iter()
        .filter(|s| {
            s.problem.is_none()
                && s.missing_at.is_none()
                && s.state != "archived"
                && in_view(s, view)
        })
        .collect();
    visible.sort_by(|a, b| (&a.name, a.priority, &a.dir).cmp(&(&b.name, b.priority, &b.dir)));
    let mut out: Vec<Resolved> = Vec::with_capacity(visible.len());
    let mut winner: Option<(&str, i64)> = None;
    for s in visible {
        let shadowed_by = match winner {
            Some((name, id)) if name == s.name => Some(id),
            _ => {
                winner = Some((&s.name, s.id));
                None
            }
        };
        out.push(Resolved {
            skill: s,
            shadowed_by,
        });
    }
    out
}

/// A task's worktree: where that task reads its repository's skills (4.2).
#[derive(Debug, Clone, PartialEq)]
pub struct Tree {
    pub project: i64,
    /// The project's main checkout: the rows of its skills have their `dir` under it.
    pub repo: PathBuf,
    pub dir: PathBuf,
}

impl Tree {
    /// `skill`'s directory inside this worktree; None for a skill that is not this repository's.
    pub fn dir_of(&self, skill: &Skill) -> Option<PathBuf> {
        if skill.kind != Kind::Repo || skill.scope() != Scope::Project(self.project) {
            return None;
        }
        let rel = Path::new(&skill.dir).strip_prefix(&self.repo).ok()?;
        Some(self.dir.join(rel))
    }
}

/// The worktree of the task whose conversation is `thread_id`, when it has one on disk.
pub fn thread_tree(conn: &Connection, thread_id: i64) -> anyhow::Result<Option<Tree>> {
    let found = conn
        .query_row(
            "SELECT t.project_id, p.path, t.worktree FROM tasks t JOIN projects p ON p.id = t.project_id
              WHERE t.thread_id = ?1 AND t.isolation = 'worktree' AND t.worktree IS NOT NULL",
            [thread_id],
            |r| {
                Ok(Tree {
                    project: r.get(0)?,
                    repo: PathBuf::from(r.get::<_, String>(1)?),
                    dir: PathBuf::from(r.get::<_, String>(2)?),
                })
            },
        )
        .optional()?;
    Ok(found.filter(|t| t.dir.join(".git").exists()))
}

mod history;
mod judge;
mod notice;
mod read;
mod rename;
mod settings;
mod stash;
mod write;

pub use history::*;
pub use judge::*;
pub use notice::*;
pub use read::*;
pub use rename::*;
pub use settings::*;
pub use stash::*;
pub use write::*;

#[cfg(test)]
mod tests;
