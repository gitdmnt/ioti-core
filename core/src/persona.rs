//! OWNER: CoreBots. SOUL.md and USER.md, plain files rendered verbatim into the frozen prefix.
//!
//! - `bots/<id>/SOUL.md`: the bot's persona, tone and conduct. Written by the user (bot edit tab) or the
//!   bot itself (file tools; it is in the bot's working directory).
//! - `USER.md` in the data dir: who the user is (name, preferences, working style), shared by every bot
//!   and shown to sub-agents too. Written by the user (Settings), the bots (file tools), the per-turn
//!   memory update pass (`user_add`/`user_rewrite` ops) and consolidation.
//!
//! Both are read when an epoch's prefix renders (`prefix::for_bot`), so edits apply from the next epoch
//! like memory. The text never goes into the DB (stats included); only op counts do.

use std::path::{Path, PathBuf};

use ioti_router::{Context, Message, Model, SystemBlock};

use crate::agent::{self, Attribution};
use crate::scopes::ScopeRef;
use crate::{Core, now_ms, thread};

pub const SOUL_FILE: &str = "SOUL.md";
pub const USER_FILE: &str = "USER.md";
/// Setting: USER.md size cap in characters. Pass writes that go over it are tidied by the smol model first.
pub const USER_MAX_KEY: &str = "user_md_max_chars";
pub const USER_MAX_DEFAULT: usize = 3_000;

/// Serializes read-modify-write of USER.md across bots (update passes of different bots run in parallel).
static USER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn soul_path(core: &Core, bot_id: i64) -> PathBuf {
    core.data_dir
        .join("bots")
        .join(bot_id.to_string())
        .join(SOUL_FILE)
}

pub fn user_path(data_dir: &Path) -> PathBuf {
    data_dir.join(USER_FILE)
}

/// File text, "" when missing or unreadable (logged).
fn read(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!("read {} failed: {e}", path.display());
            String::new()
        }
    }
}

/// Atomic write (temp file + rename) so a prefix render never sees half a file.
fn write(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_soul(core: &Core, bot_id: i64) -> String {
    read(&soul_path(core, bot_id))
}

/// SOUL.md at `path` (a turn's `TurnSetup::soul`).
pub fn read_soul_file(path: &Path) -> String {
    read(path)
}

pub fn write_soul(core: &Core, bot_id: i64, text: &str) -> anyhow::Result<()> {
    write(&soul_path(core, bot_id), text)
}

pub fn read_user(core: &Core) -> String {
    read(&user_path(&core.data_dir))
}

/// The user's own edit: written as is (no cap; consolidation tidies it later when it is over).
pub async fn write_user(core: &Core, text: &str) -> anyhow::Result<()> {
    let _g = USER_LOCK.lock().await;
    write(&user_path(&core.data_dir), text)
}

pub fn user_max(core: &Core) -> usize {
    core.db
        .setting::<usize>(USER_MAX_KEY)
        .ok()
        .flatten()
        .filter(|n| *n > 0)
        .unwrap_or(USER_MAX_DEFAULT)
}

pub fn chars(s: &str) -> usize {
    s.chars().count()
}

/// Prefix section for SOUL.md ("" when empty, so the section is skipped).
pub fn render_soul(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    format!("# Soul (SOUL.md)\n\n{t}")
}

/// The per-request reminder sent after the newest message ("" when SOUL.md is empty). The prefix holds
/// SOUL.md too, but in a long thread it is far from the reply being written and its rules (tone, how
/// short a reply is, no punctuation in short ones) stop being followed. This copy sits right before the
/// reply and is read from the file on every request, so edits to SOUL.md apply at once.
pub fn render_soul_reminder(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    format!(
        "<system-reminder>\nAutomatic reminder, not from the user and not to be answered or mentioned. \
         Your SOUL.md follows. Its persona, tone and reply patterns apply to your next reply exactly as \
         they did at the start of this conversation, however long it has run: check the pattern the \
         user's last message calls for (length, punctuation, wording) before you write.\n\n{t}\n</system-reminder>"
    )
}

/// Prefix section for USER.md ("" when empty).
pub fn render_user(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    format!("# About the user (USER.md)\n\n{t}")
}

/// A USER.md edit proposed by the update or consolidation pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserOp {
    /// Append Markdown (usually bullet lines).
    Add(String),
    /// Replace the whole file.
    Rewrite(String),
}

/// What `apply_user_ops` did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserChange {
    pub changed: bool,
    /// Ops dropped (empty text, or the result stayed over the cap after tidying).
    pub rejected: usize,
    /// A tidy call ran because the result passed the cap.
    pub tidied: bool,
}

fn append(cur: &str, add: &str) -> String {
    let (cur, add) = (cur.trim_end(), add.trim());
    if cur.is_empty() {
        format!("{add}\n")
    } else {
        format!("{cur}\n{add}\n")
    }
}

/// Applies the ops under the USER.md lock. When the result is over `user_max`, one call tidies it
/// (merge duplicates, drop the least important); if that fails or is still over, nothing is written.
/// `scope` is the memory the requests count for (`Attribution::scope`).
pub async fn apply_user_ops(
    core: &Core,
    scope: ScopeRef,
    model: &Model,
    effort: Option<ioti_router::Effort>,
    ops: &[UserOp],
) -> anyhow::Result<UserChange> {
    let mut out = UserChange::default();
    if ops.is_empty() {
        return Ok(out);
    }
    let _g = USER_LOCK.lock().await;
    let cur = read_user(core);
    let mut next = cur.clone();
    let mut applied = 0;
    for op in ops {
        match op {
            UserOp::Add(t) | UserOp::Rewrite(t) if t.trim().is_empty() => out.rejected += 1,
            UserOp::Add(t) => {
                next = append(&next, t);
                applied += 1;
            }
            UserOp::Rewrite(t) => {
                next = format!("{}\n", t.trim());
                applied += 1;
            }
        }
    }
    if next.trim() == cur.trim() {
        return Ok(out);
    }
    let max = user_max(core);
    if chars(&next) > max {
        out.tidied = true;
        match tidy(core, scope, model, effort, &next, max).await {
            Ok(t) if !t.trim().is_empty() && chars(&t) <= max => next = t,
            Ok(_) => {
                tracing::warn!("USER.md tidy stayed over {max} chars; edit dropped");
                out.rejected += applied;
                return Ok(out);
            }
            Err(e) => {
                tracing::warn!("USER.md tidy failed: {e:#}; edit dropped");
                out.rejected += applied;
                return Ok(out);
            }
        }
    }
    write(&user_path(&core.data_dir), &next)?;
    out.changed = true;
    Ok(out)
}

/// Tidies USER.md when it is over the cap (e.g. after a long manual edit). Consolidation calls it.
pub async fn tidy_if_over(
    core: &Core,
    scope: ScopeRef,
    model: &Model,
    effort: Option<ioti_router::Effort>,
) -> anyhow::Result<bool> {
    let _g = USER_LOCK.lock().await;
    let cur = read_user(core);
    let max = user_max(core);
    if chars(&cur) <= max {
        return Ok(false);
    }
    let t = tidy(core, scope, model, effort, &cur, max).await?;
    anyhow::ensure!(
        !t.trim().is_empty() && chars(&t) <= max,
        "USER.md tidy stayed over {max} chars"
    );
    write(&user_path(&core.data_dir), &t)?;
    Ok(true)
}

const TIDY_PROMPT: &str = "You tidy USER.md, the profile of the user that every assistant of this user reads: \
who they are, their preferences, how they communicate and work. Rewrite it to fit the size limit given below: \
merge duplicates, drop outdated statements and the least important details, keep every durable preference. \
Keep its language and Markdown structure (short headings and bullet points). Never invent facts. \
Reply with ONLY the new file content, no code fence and no commentary.";

async fn tidy(
    core: &Core,
    scope: ScopeRef,
    model: &Model,
    effort: Option<ioti_router::Effort>,
    text: &str,
    max: usize,
) -> anyhow::Result<String> {
    let ctx = Context {
        system: vec![SystemBlock {
            text: TIDY_PROMPT.into(),
            cache: None,
        }],
        messages: vec![Message::User {
            content: vec![ioti_router::Content::Text {
                text: format!(
                    "Limit: {max} characters (now {}).\n\n# USER.md\n\n{text}",
                    chars(text)
                ),
            }],
            timestamp: now_ms(),
        }],
        tools: vec![],
    };
    let opts = crate::roles::background_opts(4_000, effort);
    let attribution = Attribution {
        thread_kind: "memory".into(),
        scope: Some(scope),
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
    let t = thread::visible_text(&reply);
    let t = t.trim();
    // Models sometimes fence the file anyway.
    let t = ["```markdown", "```md", "```"]
        .iter()
        .find_map(|f| t.strip_prefix(f))
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(t);
    Ok(format!("{}\n", t.trim()))
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;

    use super::*;
    use crate::agent::testutil;

    #[test]
    fn missing_files_render_nothing() {
        let (core, _llm, _d) = testutil::core_only(vec![], 200_000);
        assert_eq!(read_user(&core), "");
        assert_eq!(read_soul(&core, 1), "");
        assert_eq!(render_user(""), "");
        assert_eq!(render_soul("  \n"), "");
        assert_eq!(render_soul_reminder("  \n"), "");
        assert!(
            render_soul_reminder(" Speak plainly.\n")
                .contains("\n\nSpeak plainly.\n</system-reminder>")
        );
        write_soul(&core, 1, "Speak plainly.\n").unwrap();
        assert_eq!(
            render_soul(&read_soul(&core, 1)),
            "# Soul (SOUL.md)\n\nSpeak plainly."
        );
    }

    #[tokio::test]
    async fn ops_append_and_rewrite() {
        let (core, _llm, _d) = testutil::core_only(vec![], 200_000);
        let m = testutil::model(200_000);
        let ops = [
            UserOp::Add("- Writes in Japanese".into()),
            UserOp::Add(" ".into()),
        ];
        let r = apply_user_ops(&core, ScopeRef::ALL, &m, None, &ops)
            .await
            .unwrap();
        assert_eq!((r.changed, r.rejected, r.tidied), (true, 1, false));
        let ops = [UserOp::Add("- Likes tabs".into())];
        apply_user_ops(&core, ScopeRef::ALL, &m, None, &ops)
            .await
            .unwrap();
        assert_eq!(read_user(&core), "- Writes in Japanese\n- Likes tabs\n");
        let ops = [UserOp::Rewrite("- Likes tabs".into())];
        apply_user_ops(&core, ScopeRef::ALL, &m, None, &ops)
            .await
            .unwrap();
        assert_eq!(read_user(&core), "- Likes tabs\n");
        // Same content: nothing written.
        let ops = [UserOp::Rewrite("- Likes tabs\n".into())];
        let r = apply_user_ops(&core, ScopeRef::ALL, &m, None, &ops)
            .await
            .unwrap();
        assert!(!r.changed);
    }

    #[tokio::test]
    async fn over_the_cap_is_tidied_or_dropped() {
        let (core, llm, _d) = testutil::core_only(
            vec![
                ScriptedLlm::text("```markdown\n- short\n```"),
                ScriptedLlm::text(&"x".repeat(100)),
                ScriptedLlm::text("- tidy"),
            ],
            200_000,
        );
        core.db.set_setting(USER_MAX_KEY, &40).unwrap();
        write_user(&core, "- one\n").await.unwrap();
        let m = testutil::model(200_000);
        let long = format!("- {}", "y".repeat(60));
        let ops = [UserOp::Add(long.clone())];
        let r = apply_user_ops(&core, ScopeRef::ALL, &m, None, &ops)
            .await
            .unwrap();
        assert_eq!((r.changed, r.tidied), (true, true));
        assert_eq!(read_user(&core), "- short\n");
        let prompt = thread::visible_text(llm.seen.lock().unwrap()[0].messages.last().unwrap());
        assert!(prompt.contains("Limit: 40 characters") && prompt.contains(&long));
        // The tidy reply is still over the cap: nothing is written.
        let r = apply_user_ops(&core, ScopeRef::ALL, &m, None, &ops)
            .await
            .unwrap();
        assert_eq!((r.changed, r.rejected), (false, 1));
        assert_eq!(read_user(&core), "- short\n");
        // A manual edit over the cap is tidied by `tidy_if_over`; under the cap it is left alone.
        write_user(&core, &long).await.unwrap();
        assert!(tidy_if_over(&core, ScopeRef::ALL, &m, None).await.unwrap());
        assert_eq!(read_user(&core), "- tidy\n");
        assert!(!tidy_if_over(&core, ScopeRef::ALL, &m, None).await.unwrap());
    }
}
