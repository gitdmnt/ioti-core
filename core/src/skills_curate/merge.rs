//! Merging skills that are alike (design-skills 8.3 and 8.4, SK-C2). Candidates are found by numbers alone
//! (`find`): pairs in one place (the managed skills of one project or bot, the user's global skills, one bot's
//! own) that share the first word of their names, words of name and description, the tasks they were read in or
//! lines of their bodies, and a managed skill grown too long. With none, no model is asked. With some, one
//! request goes to a bot's `default` model with those skills only; its answer is a plan the harness carries out
//! through the write path of every skill write (lock, links, secrets, the saved old text): the skill merged into
//! is rewritten or made new, the merged ones are put away with `merged_into`, and their names lead to it as old
//! names. Every line of it is in the pass's group, so the history undoes the pass at once. Locked, pinned and
//! switched-off skills, external (N5) and repository (N4) skills and a project's copy of one (N8) are in no pair.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::{anyhow, bail, ensure};
use ioti_router::{Content, Context, Message, Model, SystemBlock};
use serde::{Deserialize, Serialize};

use super::{Change, Failed, PASS, PutAway, Report, STATUS_KEY, archive, counted, movable, status};
use crate::agent::{self, Attribution};
use crate::skills::{self, Actor, Kind, Scope, Skill, Target};
use crate::{Core, now_ms, roles, thread};

/// Setting: false switches merging off (10.1). Finding nothing and asking no model is the same as off.
pub const ENABLED_KEY: &str = "skills_merge";
/// Setting: the pairs a model has looked at, `"<id>:<id>"` to the two hashes then, so a pair it left apart is
/// not asked about again until one of the two changes.
pub const JUDGED_KEY: &str = "skills_merge_judged";
/// Name and description words shared (Jaccard) from which two skills are a candidate (8.3).
pub const WORDS_AT: f64 = 0.4;
/// Threads that read both skills from which they are a candidate.
pub const COREAD_AT: i64 = 2;
/// Share of the shorter body's lines found in the other from which they are a candidate.
pub const BODY_AT: f64 = 0.5;
/// Bodies shorter than this many lines say nothing by their overlap.
const BODY_MIN_LINES: usize = 4;
/// A managed `SKILL.md` over this is a candidate by itself: detail goes to `references/` (8.3 item 8).
pub const SLIM_BYTES: usize = 16_000;
/// Skill text sent in one request; the groups beyond it wait for the next pass.
const INPUT_MAX_BYTES: usize = 120_000;
const ANSWER_TOKENS: u32 = 16_000;

/// One merging at a time: the request is awaited outside `PASS`.
static MERGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: i64,
    pub name: String,
}

/// Skills of one place that are alike by numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub kind: Kind,
    pub scope_kind: String,
    pub scope_id: Option<i64>,
    pub skills: Vec<Member>,
    /// prefix | words | coread | body | size
    pub reasons: Vec<String>,
}

struct Group {
    candidate: Candidate,
    skills: Vec<Skill>,
    /// The judged keys this group answers: its alike pairs, and a too long skill alone.
    keys: Vec<Vec<i64>>,
}

pub fn enabled(core: &Core) -> anyhow::Result<bool> {
    Ok(core.db.setting(ENABLED_KEY)?.unwrap_or(true))
}

/// A skill that may be merged from or into: one curation may put away (`movable`: managed, the user's global
/// or a bot's own; not locked, pinned, switched off or a link), and not a project's copy of its repository's
/// skill, which stands in for that skill (N8).
fn mergeable(s: &Skill) -> bool {
    counted(s) && movable(s) && s.repo_hash.is_none()
}

fn body_lines(text: &str) -> HashSet<String> {
    let body = skills::parse_frontmatter(text).map_or(text, |(_, b)| b);
    body.lines()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| l.chars().count() >= 4 && !l.starts_with("```"))
        .collect()
}

fn judged_key(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(":")
}

fn judged_value(ids: &[i64], all: &[Skill]) -> Option<String> {
    let hashes: Option<Vec<&str>> = ids
        .iter()
        .map(|id| {
            all.iter()
                .find(|s| s.id == *id && s.state != "archived")
                .map(|s| s.hash.as_str())
        })
        .collect();
    hashes.map(|h| h.join(":"))
}

/// The candidates now (8.3 item 1), without the pairs a model already left apart as they are.
fn find(core: &Core) -> anyhow::Result<Vec<Group>> {
    let all = core.db.with(|c| skills::list(c))?;
    let judged: BTreeMap<String, String> = core.db.setting(JUDGED_KEY)?.unwrap_or_default();
    let open = |ids: &[i64]| judged.get(&judged_key(ids)) != judged_value(ids, &all).as_ref();
    let coread: HashSet<(i64, i64)> = core.db.with(|c| {
        let mut st = c.prepare(
            "SELECT a.skill_id, b.skill_id FROM skill_reads a
               JOIN skill_reads b ON b.thread_id = a.thread_id AND a.skill_id < b.skill_id
              WHERE a.thread_id IS NOT NULL GROUP BY 1, 2 HAVING COUNT(DISTINCT a.thread_id) >= ?1",
        )?;
        let rows = st
            .query_map([COREAD_AT], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    })?;
    // (skill, words of name and description, lines of the body, bytes of SKILL.md)
    let mut items = Vec::new();
    for s in all.iter().filter(|s| mergeable(s)) {
        let Ok(text) = std::fs::read_to_string(Path::new(&s.dir).join(skills::SKILL_FILE)) else {
            continue;
        };
        let words = skills::words(&format!("{} {}", s.name, s.description));
        items.push((s, words, body_lines(&text), text.len()));
    }
    // Union-find over the alike pairs: a group is everything alike through some chain.
    let mut root: Vec<usize> = (0..items.len()).collect();
    fn top(root: &mut [usize], mut i: usize) -> usize {
        while root[i] != i {
            root[i] = root[root[i]];
            i = root[i];
        }
        i
    }
    let mut pairs: Vec<(usize, usize, Vec<&str>)> = Vec::new();
    for i in 0..items.len() {
        for j in i + 1..items.len() {
            let (a, aw, al, _) = &items[i];
            let (b, bw, bl, _) = &items[j];
            if (a.kind, a.scope()) != (b.kind, b.scope()) {
                continue;
            }
            let mut why = Vec::new();
            if a.name.split('-').next() == b.name.split('-').next() {
                why.push("prefix");
            }
            if skills::jaccard(aw, bw) >= WORDS_AT {
                why.push("words");
            }
            if coread.contains(&(a.id.min(b.id), a.id.max(b.id))) {
                why.push("coread");
            }
            let least = al.len().min(bl.len());
            if least >= BODY_MIN_LINES
                && al.intersection(bl).count() as f64 / least as f64 >= BODY_AT
            {
                why.push("body");
            }
            if why.is_empty() || !open(&[a.id.min(b.id), a.id.max(b.id)]) {
                continue;
            }
            let (x, y) = (top(&mut root, i), top(&mut root, j));
            root[x] = y;
            pairs.push((i, j, why));
        }
    }
    // By the root of the chain: (members, reasons, judged keys).
    type Found<'a> = (Vec<usize>, Vec<&'a str>, Vec<Vec<i64>>);
    let mut groups: BTreeMap<usize, Found> = BTreeMap::new();
    for (i, j, why) in pairs {
        let g = groups.entry(top(&mut root, i)).or_default();
        for m in [i, j] {
            if !g.0.contains(&m) {
                g.0.push(m);
            }
        }
        for w in why {
            if !g.1.contains(&w) {
                g.1.push(w);
            }
        }
        let (a, b) = (items[i].0.id, items[j].0.id);
        g.2.push(vec![a.min(b), a.max(b)]);
    }
    for (i, (s, _, _, bytes)) in items.iter().enumerate() {
        if s.kind == Kind::Managed && *bytes > SLIM_BYTES && open(&[s.id]) {
            let g = groups.entry(top(&mut root, i)).or_default();
            if !g.0.contains(&i) {
                g.0.push(i);
            }
            g.1.push("size");
            g.2.push(vec![s.id]);
        }
    }
    Ok(groups
        .into_values()
        .map(|(mut members, reasons, keys)| {
            members.sort_by_key(|i| &items[*i].0.name);
            let skills: Vec<Skill> = members.iter().map(|i| items[*i].0.clone()).collect();
            let first = &skills[0];
            Group {
                candidate: Candidate {
                    kind: first.kind,
                    scope_kind: first.scope_kind.clone(),
                    scope_id: first.scope_id,
                    skills: skills
                        .iter()
                        .map(|s| Member {
                            id: s.id,
                            name: s.name.clone(),
                        })
                        .collect(),
                    reasons: reasons.into_iter().map(Into::into).collect(),
                },
                skills,
                keys,
            }
        })
        .collect())
}

const PROMPT: &str = r#"You curate a library of skills for coding agents. A skill is a directory with a SKILL.md: a document on how to do one kind of work (steps, pitfalls, how to check). Agents see each skill's name and one-line description and read the whole document when a task matches.

Below are groups of skills that look alike by numbers (their names, descriptions, bodies, or the tasks they were read in). For each group decide: would a person keeping this library write these as separate skills, or as sections of one skill? Merge only in the second case. Skills for different kinds of work stay apart even when they share words. When in doubt, leave them.

Ways to merge:
- into the skill of the group that is the broad one: rewrite its body so that it covers the others;
- into a new umbrella skill (a new name: lowercase letters, digits and hyphens) when none of the group is the broad one;
- move long detail (tables, rare cases) out of the body into `references/<name>.md` files, which are read only when needed, and say in the body when to read each.

Write the merged skill as rules, not as a copy of its sources: keep to the points, state each lesson once, drop the story of how it was learned, task numbers and dates. Keep what is still needed of the steps, the pitfalls and the checks. Write in the language the sources are written in. Never write secrets.

A group marked "too long" holds a skill whose SKILL.md is over the size it should have: give it a shorter body and move the detail into references (a merge whose `from` is empty).

Answer with one JSON object and nothing else:
{"merges":[{"group":1,"into":"<name>","description":"<one line saying when to use the skill; needed for a new skill, else only when it must change>","from":["<name>"],"body":"<the whole new body of SKILL.md in Markdown, without frontmatter>","references":[{"file":"references/<name>.md","content":"<text>"}],"why":"<one line>"}]}
A group you leave as it is has no entry. `into` and every name in `from` are skills of that group, or `into` is a new name. A skill is in one merge at most. Answer {"merges":[]} when nothing should be merged."#;

fn place(c: &Candidate) -> String {
    match (c.kind, Scope::from_columns(&c.scope_kind, c.scope_id)) {
        (Kind::Managed, Scope::Project(id)) => format!("automatically made skills of project {id}"),
        (Kind::Managed, Scope::Bot(id)) => format!("automatically made skills of bot {id}"),
        (Kind::Bot, Scope::Bot(id)) => format!("the user's skills of bot {id}"),
        _ => "the user's skills for every bot".into(),
    }
}

fn reason_text(r: &str) -> &str {
    match r {
        "prefix" => "names start with the same word",
        "words" => "names and descriptions share words",
        "coread" => "read in the same tasks",
        "body" => "bodies share lines",
        "size" => "too long",
        other => other,
    }
}

/// What the model gets: the candidate skills only, each with its text, its read count and what tasks said of
/// it (8.3 item 3). Returns how many of `groups` fit (the first always does).
fn render(core: &Core, groups: &[Group]) -> anyhow::Result<(usize, String)> {
    let mut out = String::new();
    let mut sent = 0;
    for (n, g) in groups.iter().enumerate() {
        let mut part = format!(
            "## Group {} ({}; {})\n\n",
            n + 1,
            place(&g.candidate),
            g.candidate
                .reasons
                .iter()
                .map(|r| reason_text(r))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for s in &g.skills {
            let dir = Path::new(&s.dir);
            let text = std::fs::read_to_string(dir.join(skills::SKILL_FILE))?;
            let body = skills::parse_frontmatter(&text).map_or(text.as_str(), |(_, b)| b);
            let feedback: Vec<String> = core.db.with(|c| {
                let mut st = c.prepare(
                    "SELECT verdict || ' ' || COUNT(*) FROM skill_feedback WHERE skill_id = ?1 GROUP BY verdict ORDER BY verdict",
                )?;
                let rows = st
                    .query_map([s.id], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })?;
            part.push_str(&format!(
                "<skill name=\"{}\">\ndescription: {}\nread {} times; {}\n",
                s.name,
                s.description,
                s.read_count,
                if feedback.is_empty() {
                    "no feedback from tasks".to_string()
                } else {
                    format!("feedback from tasks: {}", feedback.join(", "))
                }
            ));
            let files = skills::files_of(dir);
            if !files.is_empty() {
                part.push_str(&format!("other files: {}\n", files.join(", ")));
            }
            part.push_str(&format!(
                "\n{}\n</skill>\n\n",
                body.trim_matches(['\r', '\n'])
            ));
        }
        if sent > 0 && out.len() + part.len() > INPUT_MAX_BYTES {
            break;
        }
        out.push_str(&part);
        sent += 1;
    }
    Ok((sent, out))
}

#[derive(Debug, Deserialize)]
struct Plan {
    #[serde(default)]
    merges: Vec<Merge>,
}

#[derive(Debug, Deserialize)]
struct Merge {
    group: usize,
    into: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    from: Vec<String>,
    body: String,
    #[serde(default)]
    references: Vec<Reference>,
    #[serde(default)]
    why: String,
}

#[derive(Debug, Deserialize)]
struct Reference {
    file: String,
    content: String,
}

/// The one request of a pass (8.3 item 3), filed under the thread kind `skill` like the reviews.
async fn ask(
    core: &Core,
    bot_id: i64,
    model: &Model,
    effort: Option<ioti_router::Effort>,
    prompt: String,
) -> anyhow::Result<Plan> {
    let ctx = Context {
        system: vec![SystemBlock {
            text: PROMPT.into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![Content::Text { text: prompt }],
            timestamp: now_ms(),
        }],
        tools: vec![],
    };
    let opts = roles::background_opts(ANSWER_TOKENS, effort);
    let attribution = Attribution {
        thread_kind: "skill".into(),
        bot_id: Some(bot_id),
        ..Default::default()
    };
    let reply = agent::complete(
        core,
        core.llm.as_ref(),
        None,
        model,
        &ctx,
        &opts,
        &attribution,
    )
    .await?;
    let reply = thread::visible_text(&reply);
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        bail!("the merge reply has no JSON object");
    };
    ensure!(start < end, "the merge reply has no JSON object");
    Ok(serde_json::from_str(&reply[start..=end])?)
}

/// `body` naming every merged skill once (8.4: whoever reads the skill can tell where a name went).
fn with_former(body: &str, from: &[Skill]) -> String {
    let missing: Vec<String> = from
        .iter()
        .map(|s| format!("`{}`", s.name))
        .filter(|n| !body.contains(n))
        .collect();
    if missing.is_empty() {
        return body.to_string();
    }
    format!("{}\n\nFormerly: {}.", body.trim_end(), missing.join(", "))
}

/// Carries out one merge of the plan. `used` holds the skills earlier merges of this plan took.
fn apply(
    core: &Core,
    report: &mut Report,
    g: &Group,
    m: &Merge,
    used: &mut HashSet<i64>,
) -> anyhow::Result<()> {
    let actor = Actor::Curator { round: report.at };
    // The row as it is now: still mergeable, and the text the model read.
    let mut take = |name: &str| -> anyhow::Result<Option<Skill>> {
        let Some(seen) = g.skills.iter().find(|s| s.name == name) else {
            return Ok(None);
        };
        ensure!(used.insert(seen.id), "`{name}` is in two merges");
        let now = core
            .db
            .with(|c| skills::get(c, seen.id))?
            .filter(|s| mergeable(s) && s.hash == seen.hash)
            .ok_or_else(|| anyhow!("`{name}` changed after it was looked at"))?;
        Ok(Some(now))
    };
    let mut from = Vec::new();
    for name in &m.from {
        ensure!(*name != m.into, "`{name}` cannot be merged into itself");
        from.push(take(name)?.ok_or_else(|| anyhow!("`{name}` is not a skill of the group"))?);
    }
    let body = with_former(&m.body, &from);
    let names: Vec<&str> = from.iter().map(|s| s.name.as_str()).collect();
    let (target, action) = match take(&m.into)? {
        Some(into) => {
            ensure!(
                !from.is_empty() || g.keys.contains(&vec![into.id]),
                "nothing is merged into `{}`",
                into.name
            );
            let summary = match names.is_empty() {
                true => format!("made shorter: {}", m.why),
                false => format!("merged {} into it: {}", names.join(", "), m.why),
            };
            let t = skills::rewrite(
                core,
                actor,
                &into,
                m.description.as_deref(),
                &body,
                &skills::sanitize_description(&summary),
            )?;
            (t, "rewritten")
        }
        None => {
            ensure!(
                from.len() >= 2,
                "a new skill `{}` needs two or more skills merged into it",
                m.into
            );
            let description = m
                .description
                .as_deref()
                .ok_or_else(|| anyhow!("the new skill `{}` has no description", m.into))?;
            let c = &g.candidate;
            let target = match (c.kind, Scope::from_columns(&c.scope_kind, c.scope_id)) {
                (Kind::Managed, scope) => Target::Managed(scope),
                (Kind::Bot, Scope::Bot(id)) => Target::Bot(id),
                (Kind::Shared, _) => Target::Shared,
                _ => bail!("no place for a new skill"),
            };
            let t = skills::create(
                core,
                target,
                actor,
                &m.into,
                description,
                &body,
                Some(&names.join(", ")),
            )?;
            (t, "created")
        }
    };
    report.changes.push(Change {
        skill_id: target.id,
        name: target.name.clone(),
        kind: target.kind,
        action: action.into(),
        days: 0,
        reason: None,
        to: None,
        into: None,
    });
    for r in &m.references {
        skills::write_file(core, actor, &target, &r.file, &r.content)?;
    }
    for s in &from {
        let to = super::stash_target(&core.data_dir, s, now_ms())?;
        let summary = format!("merged into {}; moved to {}", target.name, to.display());
        let put = PutAway {
            reason: "merged",
            summary: &summary,
            to: &to,
            group: &report.group_id,
            into: Some(&target),
        };
        archive(core, s, &put)?;
        report.changes.push(Change {
            skill_id: s.id,
            name: s.name.clone(),
            kind: s.kind,
            action: "merged".into(),
            days: 0,
            reason: Some("merged".into()),
            to: Some(to.to_string_lossy().into_owned()),
            into: Some(target.name.clone()),
        });
    }
    Ok(())
}

/// The pairs the model has now looked at, as the skills are after its merges; entries of skills gone since are
/// dropped.
fn remember(core: &Core, groups: &[Group]) -> anyhow::Result<()> {
    let all = core.db.with(|c| skills::list(c))?;
    let mut judged: BTreeMap<String, String> = core.db.setting(JUDGED_KEY)?.unwrap_or_default();
    for ids in groups.iter().flat_map(|g| &g.keys) {
        if let Some(v) = judged_value(ids, &all) {
            judged.insert(judged_key(ids), v);
        }
    }
    judged.retain(|k, _| {
        k.split(':').all(|id| {
            all.iter()
                .any(|s| s.id.to_string() == id && s.state != "archived")
        })
    });
    core.db.set_setting(JUDGED_KEY, &judged)
}

async fn merge(core: &Core, bot: Option<i64>, report: &mut Report) -> anyhow::Result<()> {
    if !enabled(core)? {
        return Ok(());
    }
    let _one = MERGING.lock().await;
    let groups = find(core)?;
    report.candidates = groups.iter().map(|g| g.candidate.clone()).collect();
    if report.dry_run || groups.is_empty() {
        return Ok(());
    }
    let bot = match bot {
        Some(id) => crate::bots::get(core, id)?,
        None => crate::bots::list(core)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("there is no bot whose model could be asked"))?,
    };
    let role = roles::for_bot(&bot, roles::DEFAULT)?;
    let model = core
        .catalog
        .get(&role.model)
        .ok_or_else(|| anyhow!("unknown model `{}`", role.model))?;
    let (sent, prompt) = render(core, &groups)?;
    let groups = &groups[..sent];
    let plan = ask(core, bot.id, &model, role.effort, prompt).await?;
    let _pass = PASS.lock().unwrap_or_else(|e| e.into_inner());
    let mut used = HashSet::new();
    for m in &plan.merges {
        let done = match m.group.checked_sub(1).and_then(|n| groups.get(n)) {
            Some(g) => apply(core, report, g, m, &mut used),
            None => Err(anyhow!("there is no group {}", m.group)),
        };
        if let Err(e) = done {
            report.failed.push(Failed {
                skill_id: 0,
                name: m.into.clone(),
                error: format!("{e:#}"),
            });
        }
    }
    remember(core, groups)
}

/// Merging after the part of a pass without a model: the candidates into `report`, and, unless it is a dry
/// run, the one request and what it decided. A failure is told in the report; the pass itself stands.
pub(super) async fn after(core: &Core, bot: Option<i64>, report: &mut Report) {
    if let Err(e) = merge(core, bot, report).await {
        tracing::warn!("skill merging failed: {e:#}");
        report.merge_error = Some(format!("{e:#}"));
    }
    if report.dry_run {
        return;
    }
    let saved = status(core).and_then(|mut st| {
        st.last = Some(report.clone());
        core.db.set_setting(STATUS_KEY, &st)
    });
    if let Err(e) = saved {
        tracing::warn!("skill curation: cannot save the result: {e:#}");
    }
}

#[cfg(test)]
mod tests;
