//! OWNER: CoreBots. Answer forms: decisions a bot puts to the user as a form (`ask_user`).
//!
//! After the bot explained a queue entry in the chat, it asks the decisions here instead of in prose: each
//! question has options, a recommendation and always a free-text field. Showing a form does not block the
//! bot: the tool returns at once and the turn ends. The user's submission arrives in the bot's main thread as
//! system input, which starts a turn; the bot then passes the answers on (`task_message`, `queue` resolve).
//!
//! `open` → `answered`; `dismissed` closes without an answer: the user's 「破棄」 button, the bot's
//! `ask_user` withdraw, a newer form for the same queue entry, an answer to another form of that entry, or
//! the entry being closed or released. Withdrawing a form never moves its entry. The first close wins: an
//! answer to a form that is no longer open is refused and nothing reaches the bot. Open forms survive a
//! restart and count on the Dock badge.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::i18n::{self, Msg};
use crate::{
    Core, CoreEvent, Notification, NotificationKind, bots, notify, now_ms, reports, tasks,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Question {
    /// Short key, unique in the form; quoted back with the answer.
    #[serde(default)]
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub recommended: Option<String>,
    #[serde(default)]
    pub reason: String,
    /// Several options may be chosen.
    #[serde(default)]
    pub multi: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Answer {
    pub id: String,
    /// The chosen options (at most one unless the question is `multi`).
    #[serde(default)]
    pub selected: Vec<String>,
    /// The free-text field every question has.
    #[serde(default)]
    pub other: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Form {
    pub id: i64,
    pub bot_id: i64,
    /// The report queue entry the questions come from.
    pub entry_id: Option<i64>,
    pub task_id: Option<i64>,
    pub task_title: Option<String>,
    /// open|answered|dismissed
    pub status: String,
    pub title: String,
    pub questions: Vec<Question>,
    pub answers: Vec<Answer>,
    pub created_at: i64,
    pub closed_at: Option<i64>,
}

const SELECT: &str = "SELECT f.id, f.bot_id, f.entry_id, f.task_id, t.title, f.status, f.title, f.questions, f.answers, f.created_at, f.closed_at
     FROM user_forms f LEFT JOIN tasks t ON t.id = f.task_id";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Form> {
    Ok(Form {
        id: r.get(0)?,
        bot_id: r.get(1)?,
        entry_id: r.get(2)?,
        task_id: r.get(3)?,
        task_title: r.get(4)?,
        status: r.get(5)?,
        title: r.get(6)?,
        questions: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
        answers: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
        created_at: r.get(9)?,
        closed_at: r.get(10)?,
    })
}

fn get_in(c: &Connection, id: i64) -> anyhow::Result<Form> {
    c.query_row(&format!("{SELECT} WHERE f.id = ?1"), [id], row)
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("form #{id} not found"))
}

pub fn get(core: &Core, id: i64) -> anyhow::Result<Form> {
    core.db.with(|c| get_in(c, id))
}

/// Open forms of the bot (`None` = every bot), oldest first.
pub fn list(core: &Core, bot_id: Option<i64>) -> anyhow::Result<Vec<Form>> {
    core.db.with(|c| {
        Ok(c.prepare(&format!(
            "{SELECT} WHERE (?1 IS NULL OR f.bot_id = ?1) AND f.status = 'open' ORDER BY f.id"
        ))?
        .query_map([bot_id], row)?
        .collect::<rusqlite::Result<_>>()?)
    })
}

/// Trims every field, numbers questions without an id and rejects malformed ones.
fn validate(questions: &[Question]) -> anyhow::Result<Vec<Question>> {
    anyhow::ensure!(!questions.is_empty(), "nothing to ask");
    let mut out: Vec<Question> = Vec::new();
    for (n, q) in questions.iter().enumerate() {
        let n = n + 1;
        let question = q.question.trim();
        anyhow::ensure!(!question.is_empty(), "question {n}: question is empty");
        let options: Vec<String> = q
            .options
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let recommended = q
            .recommended
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let Some(r) = &recommended {
            anyhow::ensure!(
                options.contains(r),
                "question {n}: recommended `{r}` is not one of its options"
            );
        }
        let id = match q.id.trim() {
            "" => n.to_string(),
            id => id.to_owned(),
        };
        anyhow::ensure!(
            out.iter().all(|o| o.id != id),
            "question {n}: id `{id}` is used twice"
        );
        out.push(Question {
            id,
            question: question.into(),
            options,
            recommended,
            reason: q.reason.trim().into(),
            multi: q.multi,
        });
    }
    Ok(out)
}

/// Shows a form to the user. `entry_id` ties it to a report queue entry of the bot (its task is then the
/// form's task); an open form for the same entry is replaced. Raises one needs_input notification.
pub fn create(
    core: &Arc<Core>,
    bot_id: i64,
    title: &str,
    entry_id: Option<i64>,
    task_id: Option<i64>,
    questions: &[Question],
) -> anyhow::Result<Form> {
    let questions = validate(questions)?;
    let mut task_id = task_id;
    if let Some(e) = entry_id {
        let entry = reports::get(core, e)?;
        anyhow::ensure!(entry.bot_id == bot_id, "queue entry #{e} not found");
        task_id = task_id.or(entry.task_id);
    }
    if let Some(t) = task_id {
        anyhow::ensure!(tasks::get(core, t)?.bot_id == bot_id, "task #{t} not found");
    }
    let now = now_ms();
    let (id, replaced) = core.db.with(|c| {
        let tx = c.transaction()?;
        let replaced: Vec<i64> = match entry_id {
            Some(e) => tx
                .prepare("UPDATE user_forms SET status = 'dismissed', closed_at = ?2 WHERE entry_id = ?1 AND status = 'open' RETURNING id")?
                .query_map(params![e, now], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
            None => Vec::new(),
        };
        tx.execute(
            "INSERT INTO user_forms(bot_id, entry_id, task_id, title, questions, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![bot_id, entry_id, task_id, title.trim(), serde_json::to_string(&questions)?, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok((id, replaced))
    })?;
    for old in replaced {
        changed(core, old, bot_id, "dismissed");
    }
    let f = get(core, id)?;
    changed(core, f.id, f.bot_id, &f.status);
    notify_new(core, &f);
    Ok(f)
}

fn notify_new(core: &Arc<Core>, f: &Form) {
    let name = bots::get(core, f.bot_id)
        .map(|b| b.name)
        .unwrap_or_default();
    let lang = i18n::lang(core);
    let topic = match (f.title.is_empty(), &f.task_title) {
        (false, _) => f.title.clone(),
        (true, Some(t)) => t.clone(),
        (true, None) => Msg::AnswerForm.text(lang),
    };
    let note = Notification {
        kind: NotificationKind::NeedsInput,
        title: format!("{name}: {topic}"),
        body: Msg::FormQuestions {
            n: f.questions.len(),
        }
        .text(lang),
        link: Some(format!("harness://bot/{}", f.bot_id)),
        bot_id: Some(f.bot_id),
    };
    // Discord may retry for a while; the asking turn must not wait for it.
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let core = core.clone();
        rt.spawn(async move {
            if let Err(e) = notify::send(&core, note).await {
                tracing::warn!("form notification failed: {e:#}");
            }
        });
    }
}

/// The submission as the bot reads it: every question with what the user chose and wrote, then what to do.
pub fn render_answers(f: &Form) -> String {
    let mut out = format!("The user answered form #{}", f.id);
    if !f.title.is_empty() {
        out.push_str(&format!(" \"{}\"", f.title));
    }
    out.push_str(&origin(f));
    out.push_str(".\n");
    for q in &f.questions {
        out.push_str(&format!("- [{}] {}\n", q.id, q.question));
        let a = f.answers.iter().find(|a| a.id == q.id);
        let selected = a.map(|a| a.selected.join(" | ")).unwrap_or_default();
        let other = a.map(|a| a.other.as_str()).unwrap_or("");
        if !selected.is_empty() {
            out.push_str(&format!("  answer: {selected}\n"));
        }
        if !other.is_empty() {
            out.push_str(&format!("  other: {other}\n"));
        }
        if selected.is_empty() && other.is_empty() {
            out.push_str("  answer: (left empty)\n");
        }
    }
    match (f.task_id, f.entry_id) {
        (Some(t), Some(e)) => out.push_str(&format!(
            "Pass the answers to the task with task_message {{\"id\": {t}, ...}} (quote the ids), then call \
             queue {{\"action\": \"resolve\", \"id\": {e}}}."
        )),
        (Some(t), None) => out.push_str(&format!(
            "Pass the answers to the task with task_message {{\"id\": {t}, ...}} (quote the ids)."
        )),
        (None, Some(e)) => out.push_str(&format!(
            "Act on the answers, then call queue {{\"action\": \"resolve\", \"id\": {e}}}."
        )),
        (None, None) => {}
    }
    out.trim_end().to_owned()
}

/// Where the form comes from, e.g. ` (queue entry #3, task #5 "Title")`; empty when it has neither.
fn origin(f: &Form) -> String {
    let mut from = Vec::new();
    if let Some(e) = f.entry_id {
        from.push(format!("queue entry #{e}"));
    }
    if let Some(t) = f.task_id {
        from.push(match &f.task_title {
            Some(title) => format!("task #{t} \"{title}\""),
            None => format!("task #{t}"),
        });
    }
    if from.is_empty() {
        String::new()
    } else {
        format!(" ({})", from.join(", "))
    }
}

/// One question the user ticked to ask about; `text` is what they want to know (empty: just explain it).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ask {
    pub id: String,
    #[serde(default)]
    pub text: String,
}

/// The user's "send questions" button: the ticked questions and what the user wrote about each go to the
/// bot's main thread as one system input, which starts one bot turn. The form stays open.
pub fn explain(core: &Arc<Core>, id: i64, asks: &[Ask]) -> anyhow::Result<()> {
    let f = get(core, id)?;
    anyhow::ensure!(f.status == "open", "form #{id} is already {}", f.status);
    anyhow::ensure!(!asks.is_empty(), "no question was picked");
    for a in asks {
        anyhow::ensure!(
            f.questions.iter().any(|q| q.id == a.id),
            "form #{id} has no question `{}`",
            a.id
        );
    }
    bots::enqueue_system_input(core, f.bot_id, render_explain(&f, asks))
}

/// The request as the bot reads it: each asked question as the form shows it (in form order) with the
/// user's question about it, then what is wanted.
pub fn render_explain(f: &Form, asks: &[Ask]) -> String {
    let mut out = format!("The user asks about form #{}", f.id);
    if !f.title.is_empty() {
        out.push_str(&format!(" \"{}\"", f.title));
    }
    out.push_str(&origin(f));
    out.push_str(".\n");
    for q in &f.questions {
        let Some(a) = asks.iter().find(|a| a.id == q.id) else {
            continue;
        };
        out.push_str(&format!("- [{}] {}\n", q.id, q.question));
        for o in &q.options {
            out.push_str(&format!("  option: {o}\n"));
        }
        if let Some(r) = &q.recommended {
            out.push_str(&format!("  recommended: {r}\n"));
        }
        if !q.reason.is_empty() {
            out.push_str(&format!("  reason: {}\n", q.reason));
        }
        let text = a.text.trim();
        if text.is_empty() {
            out.push_str("  the user asks: (nothing written) explain this question in detail\n");
        } else {
            out.push_str(&format!("  the user asks: {text}\n"));
        }
    }
    out.push_str(
        "Answer in the chat in plain words, question by question. Where the user wrote nothing, explain what \
         is being decided, what each option means in practice and what follows from it, and why you recommend \
         what you do. Do not answer the form for the user and do not call ask_user again: the form stays open \
         and the user answers there.",
    );
    out
}

/// Why a closed form takes no answer, as the caller (UI or bot) reads it.
fn closed_error(f: &Form) -> anyhow::Error {
    match f.status.as_str() {
        "answered" => anyhow::anyhow!(
            "form #{} was already answered; this answer was not sent",
            f.id
        ),
        _ => anyhow::anyhow!("form #{} was withdrawn; this answer was not sent", f.id),
    }
}

/// The user's submission: stores the answers and hands them to the bot's main thread as system input, which
/// starts a bot turn. Answers to unknown questions are dropped; a single-choice question keeps one option.
/// The first answer wins: a form that is no longer open (answered, withdrawn) refuses it. Other open forms
/// for the same queue entry are withdrawn in the same transaction, so they cannot be answered as well.
pub fn answer(core: &Arc<Core>, id: i64, answers: &[Answer]) -> anyhow::Result<Form> {
    let f = get(core, id)?;
    if f.status != "open" {
        return Err(closed_error(&f));
    }
    let mut kept = Vec::new();
    for q in &f.questions {
        let Some(a) = answers.iter().find(|a| a.id == q.id) else {
            continue;
        };
        let mut selected: Vec<String> = a
            .selected
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if !q.multi {
            selected.truncate(1);
        }
        kept.push(Answer {
            id: q.id.clone(),
            selected,
            other: a.other.trim().into(),
        });
    }
    let now = now_ms();
    let siblings = core.db.with(|c| {
        let tx = c.transaction()?;
        let n = tx.execute(
            "UPDATE user_forms SET status = 'answered', answers = ?2, closed_at = ?3 WHERE id = ?1 AND status = 'open'",
            params![id, serde_json::to_string(&kept)?, now],
        )?;
        if n == 0 {
            return Ok(None);
        }
        let siblings: Vec<i64> = match f.entry_id {
            Some(e) => tx
                .prepare("UPDATE user_forms SET status = 'dismissed', closed_at = ?3 WHERE entry_id = ?1 AND id != ?2 AND status = 'open' RETURNING id")?
                .query_map(params![e, id, now], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
            None => Vec::new(),
        };
        tx.commit()?;
        Ok(Some(siblings))
    })?;
    let f = get(core, id)?;
    let Some(siblings) = siblings else {
        return Err(closed_error(&f));
    };
    for s in &siblings {
        changed(core, *s, f.bot_id, "dismissed");
    }
    changed(core, f.id, f.bot_id, &f.status);
    let mut text = render_answers(&f);
    if !siblings.is_empty() {
        let ids: Vec<String> = siblings.iter().map(|s| format!("#{s}")).collect();
        text.push_str(&format!(
            "\nThe other open form(s) for this queue entry ({}) were withdrawn: do not ask these questions again.",
            ids.join(", ")
        ));
    }
    bots::enqueue_system_input(core, f.bot_id, text)?;
    Ok(f)
}

/// Withdraws an open form without an answer: the user's 「破棄」 button (`bot_id` None) or the bot's
/// `ask_user` withdraw (only its own forms). The queue entry stays as it is; nobody is told.
pub fn withdraw(core: &Core, bot_id: Option<i64>, id: i64) -> anyhow::Result<Form> {
    let f = get(core, id)?;
    anyhow::ensure!(bot_id.is_none_or(|b| b == f.bot_id), "form #{id} not found");
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE user_forms SET status = 'dismissed', closed_at = ?2 WHERE id = ?1 AND status = 'open'",
            params![id, now_ms()],
        )?)
    })?;
    let f = get(core, id)?;
    anyhow::ensure!(n == 1, "form #{id} is already {}", f.status);
    changed(core, f.id, f.bot_id, &f.status);
    Ok(f)
}

/// Forms of the entry the user answered since it was last taken (all of them when it is not taken). A new
/// form for the entry then most likely repeats one of them.
pub fn answered_for_entry(core: &Core, entry_id: i64) -> anyhow::Result<Vec<i64>> {
    let since = reports::get(core, entry_id)?.taken_at.unwrap_or(0);
    core.db.with(|c| {
        Ok(c.prepare(
            "SELECT id FROM user_forms WHERE entry_id = ?1 AND status = 'answered' AND closed_at >= ?2 ORDER BY id",
        )?
        .query_map(params![entry_id, since], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
    })
}

/// The queue entry was resolved or dismissed: its open forms are moot.
pub(crate) fn close_for_entry(core: &Core, entry_id: i64, bot_id: i64) -> anyhow::Result<()> {
    let ids: Vec<i64> = core.db.with(|c| {
        Ok(c.prepare("UPDATE user_forms SET status = 'dismissed', closed_at = ?2 WHERE entry_id = ?1 AND status = 'open' RETURNING id")?
            .query_map(params![entry_id, now_ms()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    })?;
    for id in ids {
        changed(core, id, bot_id, "dismissed");
    }
    Ok(())
}

fn changed(core: &Core, form_id: i64, bot_id: i64, status: &str) {
    core.emit(CoreEvent::FormChanged {
        form_id,
        bot_id,
        status: status.into(),
    });
    if let Err(e) = notify::refresh_badge(core) {
        tracing::warn!("badge refresh failed: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use router::ScriptedLlm;
    use serde_json::{Value, json};

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::agent::{Tool, ToolCx};
    use crate::bots::BotInput;
    use crate::tasks::TaskInput;
    use crate::tools;

    const NOOP: &str = r#"{"ops":[]}"#;

    async fn call(tools: &[Arc<dyn Tool>], name: &str, args: Value) -> (String, bool) {
        let cx = ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            web: None,
        };
        let tool = tools.iter().find(|t| t.def().name == name).unwrap();
        let out = tool.call(args, &cx).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (text, out.is_error)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ask_user_shows_a_form_and_the_answer_reaches_the_bot() {
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let new_bot = |name: &str| {
            let input = BotInput {
                name: name.into(),
                model: "test/m".into(),
                ..Default::default()
            };
            bots::create(&core, &input).unwrap()
        };
        let (bot, other) = (new_bot("Ann"), new_bot("Bob"));
        let input = TaskInput {
            title: "A".into(),
            instruction: "go".into(),
            ..Default::default()
        };
        let task = tasks::create(&core, bot.id, &input).unwrap();
        eventually(|| tasks::get(&core, task.id).unwrap().status == "done").await;
        let sub = tools::sub_agent_tools(&core, bot.id, task.id);
        assert!(
            sub.iter().all(|t| t.def().name != "ask_user"),
            "tasks do not get ask_user"
        );
        call(
            &sub,
            "ask",
            json!({"context": "c", "decisions": [{"id": "x", "question": "x?"}]}),
        )
        .await;
        let main = tools::task_tools(&core, bot.id);
        let theirs = tools::task_tools(&core, other.id);
        let q = |id: &str| json!({"id": id, "question": format!("{id}?"), "options": ["a", "b"], "recommended": "a"});

        let (out, err) = call(&main, "ask_user", json!({"questions": []})).await;
        assert!(err && out.contains("nothing to ask"), "{out}");
        let (out, err) = call(
            &main,
            "ask_user",
            json!({"questions": [{"question": "q", "options": ["a"], "recommended": "z"}]}),
        )
        .await;
        assert!(err && out.contains("not one of its options"), "{out}");
        // Another bot cannot attach a form to this bot's entry.
        let (out, err) = call(
            &theirs,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        assert!(err && out.contains("not found"), "{out}");

        let mut events = core.events.subscribe();
        let (out, err) = call(
            &main,
            "ask_user",
            json!({"title": "Pick", "entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        assert!(!err && out.starts_with("Form #1 is shown"), "{out}");
        // A newer form for the same entry replaces the open one.
        let two = json!({"title": "Pick", "entry_id": 1, "questions": [q("x"), {"id": "y", "question": "y?", "options": ["a", "b"], "multi": true}]});
        let (out, _) = call(&main, "ask_user", two).await;
        assert!(out.starts_with("Form #2 is shown"), "{out}");
        assert_eq!(get(&core, 1).unwrap().status, "dismissed");
        let open = list(&core, None).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!((open[0].id, open[0].task_id), (2, Some(task.id)));
        assert!(list(&core, Some(other.id)).unwrap().is_empty());
        let mut badge = 0;
        while let Ok(ev) = events.try_recv() {
            if let CoreEvent::Badge { count } = ev {
                badge = count;
            }
        }
        // The taken-or-queued entry (queued: 1) plus the open form.
        assert_eq!(badge, 2);

        let answers = vec![
            Answer {
                id: "x".into(),
                selected: vec!["b".into(), "a".into()],
                other: " but later ".into(),
            },
            Answer {
                id: "nope".into(),
                ..Default::default()
            },
        ];
        // "Send questions": the ticked questions go to the bot in form order; the form stays open.
        let open = get(&core, 2).unwrap();
        let ask = |id: &str, text: &str| Ask {
            id: id.into(),
            text: text.into(),
        };
        let text = render_explain(&open, &[ask("y", " why? "), ask("x", "")]);
        assert!(
            text.starts_with("The user asks about form #2 \"Pick\" (queue entry #1, task #1 \"A\").\n- [x] x?\n  option: ")
                && text.contains("  the user asks: (nothing written) explain this question in detail\n- [y] y?\n")
                && text.contains("  the user asks: why?\n")
                && text.contains("Do not answer the form for the user"),
            "{text}"
        );
        assert!(explain(&core, 2, &[ask("x", ""), ask("nope", "")]).is_err());
        assert!(explain(&core, 2, &[]).is_err());
        assert_eq!(get(&core, 2).unwrap().status, "open");

        let f = answer(&core, 2, &answers).unwrap();
        assert_eq!(f.status, "answered");
        assert_eq!(f.answers.len(), 1, "unknown ids are dropped");
        assert_eq!(f.answers[0].selected, vec!["b"], "single choice keeps one");
        let text = render_answers(&f);
        assert!(
            text.starts_with("The user answered form #2 \"Pick\" (queue entry #1, task #1 \"A\").\n- [x] x?\n  answer: b\n  other: but later\n- [y] y?\n  answer: (left empty)\n"),
            "{text}"
        );
        assert!(
            text.ends_with("queue {\"action\": \"resolve\", \"id\": 1}."),
            "{text}"
        );
        // The first answer wins: a second one is refused and says why.
        let err = format!("{:#}", answer(&core, 2, &answers).unwrap_err());
        assert!(
            err.contains("already answered") && err.contains("not sent"),
            "{err}"
        );
        assert!(withdraw(&core, None, 2).is_err());
        assert!(
            explain(&core, 2, &[ask("x", "")]).is_err(),
            "closed forms explain nothing"
        );

        // A new form for an entry whose form was answered is shown, with a hint to withdraw a repeat.
        let (out, err) = call(
            &main,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        assert!(
            !err && out.starts_with("Form #3 is shown")
                && out.contains("already answered form #2 for queue entry #1")
                && out.contains("{\"action\": \"withdraw\", \"id\": 3}"),
            "{out}"
        );
        // The bot withdraws it; another bot cannot, and the entry does not move.
        let (out, err) = call(&theirs, "ask_user", json!({"action": "withdraw", "id": 3})).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw"})).await;
        assert!(err && out.contains("needs `id`"), "{out}");
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw", "id": 3})).await;
        assert!(
            !err && out
                == "Withdrew form #3: the user no longer sees it. Queue entry #1 is unchanged.",
            "{out}"
        );
        assert_eq!(get(&core, 3).unwrap().status, "dismissed");
        assert_eq!(reports::get(&core, 1).unwrap().status, "queued");
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw", "id": 3})).await;
        assert!(err && out.contains("already dismissed"), "{out}");
        let err = format!("{:#}", answer(&core, 3, &answers).unwrap_err());
        assert!(
            err.contains("was withdrawn") && err.contains("not sent"),
            "{err}"
        );
        let (out, err) = call(&main, "ask_user", json!({"action": "nope"})).await;
        assert!(err && out.contains("Unknown action"), "{out}");

        // The user's 破棄 withdraws a form of a taken entry; the entry stays taken.
        call(&main, "queue", json!({"action": "take", "id": 1})).await;
        call(
            &main,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        assert_eq!(withdraw(&core, None, 4).unwrap().status, "dismissed");
        let e = reports::get(&core, 1).unwrap();
        assert!(e.status == "taken" && e.taken_at.is_some());
        // A form without an entry is only closed.
        call(&main, "ask_user", json!({"questions": [q("x")]})).await;
        assert_eq!(withdraw(&core, None, 5).unwrap().status, "dismissed");

        // An answer withdraws the entry's other open forms (here one left over from before forms replaced
        // each other), so they cannot be answered as well.
        call(
            &main,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        let dup = serde_json::to_string(&[Question {
            id: "x".into(),
            question: "x?".into(),
            ..Default::default()
        }])
        .unwrap();
        core.db
            .with(|c| {
                Ok(c.execute(
                    "INSERT INTO user_forms(id, bot_id, entry_id, questions, created_at) VALUES (7, ?1, 1, ?2, 0)",
                    params![bot.id, dup],
                )?)
            })
            .unwrap();
        assert_eq!(list(&core, Some(bot.id)).unwrap().len(), 2);
        assert_eq!(answer(&core, 6, &answers).unwrap().status, "answered");
        assert_eq!(get(&core, 7).unwrap().status, "dismissed");
        let err = format!("{:#}", answer(&core, 7, &answers).unwrap_err());
        assert!(err.contains("was withdrawn"), "{err}");

        // Resolving the entry closes a form that is still open for it.
        call(
            &main,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        call(&main, "queue", json!({"action": "resolve", "id": 1})).await;
        assert_eq!(get(&core, 8).unwrap().status, "dismissed");
        assert!(list(&core, None).unwrap().is_empty());
    }
}
