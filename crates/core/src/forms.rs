//! OWNER: CoreBots. Answer forms: decisions a bot puts to the user as a form (`ask_user`).
//!
//! After the bot explained a queue entry in the chat, it asks the decisions here instead of in prose: each
//! question has options, a recommendation and always a free-text field. Showing a form does not block the
//! bot: the tool returns at once and the turn ends. The user's submission arrives in the bot's main thread as
//! system input, which starts a turn; the bot then passes the answers on (`task_message`, `queue` resolve).
//!
//! `open` → `answered`; `dismissed` closes without an answer: the user's 「破棄」 button, the bot's
//! `ask_user` withdraw, an answer to another form of that entry, or the entry being closed or released (the
//! user's 「後で」 on the form or 「保留に戻す」 in the queue). An entry has one open form: asking again for it
//! adds the questions to that form. Withdrawing a form never moves its entry. The first close wins: an
//! answer to a form that is no longer open is refused and nothing reaches the bot. Open forms survive a
//! restart and count on the Dock badge.
//!
//! An open form is just the bot's unanswered questions, not bound to where it was shown. In the app the
//! user answers in the form. Discord has no form: a form opened while the conversation is there is posted
//! with numbered questions and lettered options (`discord::render_form_notice`), and the user replies in
//! words. When the conversation moves to Discord while forms are unanswered, a short note beside the
//! message names them (`discord_hint`); the bot fetches them with `ask_user` list (`render_unanswered`)
//! when it needs them, and records a reply that answers one with `ask_user` answer (`answer_from_discord`),
//! which is the app's answer with `answered_via = discord`. The bot may do so only while the newest user
//! message came from Discord after the form was shown; a partial answer records nothing (the bot asks
//! about the rest), and the first answer wins as in the app.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::i18n::{self, Msg};
use crate::{
    Core, CoreEvent, Notification, NotificationKind, bots, notify, now_ms, reports, tasks, thread,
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
    /// Where an answered form was answered: `discord` (the bot recorded the user's Discord reply with
    /// `ask_user` answer); `None` = in the app.
    pub via: Option<String>,
}

const SELECT: &str = "SELECT f.id, f.bot_id, f.entry_id, f.task_id, t.title, f.status, f.title, f.questions, f.answers, f.created_at, f.closed_at, f.answered_via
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
        via: r.get(11)?,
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

/// What `create` did: showed a new form, or added the questions to the entry's open form.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub form: Form,
    /// Set when the questions went into the entry's open form instead of a new one.
    pub merged: Option<Merged>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Merged {
    /// Ids of the questions that were new to the form, in order.
    pub added: Vec<String>,
    /// Ids of the questions whose earlier version was replaced.
    pub replaced: Vec<String>,
}

/// The open form's questions with `new` merged in: a question whose id is already there replaces it in
/// place, the others are appended in order.
fn merge(old: &[Question], new: Vec<Question>) -> (Vec<Question>, Merged) {
    let mut out = old.to_vec();
    let mut m = Merged::default();
    for q in new {
        match out.iter_mut().find(|o| o.id == q.id) {
            Some(o) => {
                m.replaced.push(q.id.clone());
                *o = q;
            }
            None => {
                m.added.push(q.id.clone());
                out.push(q);
            }
        }
    }
    (out, m)
}

/// Shows a form to the user. `entry_id` ties it to a report queue entry of the bot (its task is then the
/// form's task). One open form per entry: when the entry already has one, the questions go into it (same id:
/// replaced in place, else appended) and nothing new is shown or notified. A new form raises one
/// needs_input notification.
pub fn create(
    core: &Arc<Core>,
    bot_id: i64,
    title: &str,
    entry_id: Option<i64>,
    task_id: Option<i64>,
    questions: &[Question],
) -> anyhow::Result<Shown> {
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
    let title = title.trim();
    let (id, merged) = core.db.with(|c| {
        let tx = c.transaction()?;
        // The newest open form of the entry takes the questions; the check and the update share the
        // transaction, so an answer cannot slip in between.
        let open = match entry_id {
            Some(e) => tx
                .query_row(
                    &format!("{SELECT} WHERE f.entry_id = ?1 AND f.status = 'open' ORDER BY f.id DESC LIMIT 1"),
                    [e],
                    row,
                )
                .optional()?,
            None => None,
        };
        let out = match open {
            Some(f) => {
                let (all, m) = merge(&f.questions, questions.clone());
                let title = if f.title.is_empty() { title } else { f.title.as_str() };
                tx.execute(
                    "UPDATE user_forms SET questions = ?2, title = ?3 WHERE id = ?1",
                    params![f.id, serde_json::to_string(&all)?, title],
                )?;
                (f.id, Some(m))
            }
            None => {
                tx.execute(
                    "INSERT INTO user_forms(bot_id, entry_id, task_id, title, questions, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![bot_id, entry_id, task_id, title, serde_json::to_string(&questions)?, now],
                )?;
                (tx.last_insert_rowid(), None)
            }
        };
        tx.commit()?;
        Ok(out)
    })?;
    let f = get(core, id)?;
    changed(core, f.id, f.bot_id, &f.status);
    if merged.is_none() {
        notify_new(core, &f);
    }
    Ok(Shown { form: f, merged })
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
    if f.via.as_deref() == Some("discord") {
        out.push_str(" in Discord (you recorded their reply with ask_user answer)");
    }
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
    match (f.status.as_str(), f.via.as_deref()) {
        ("answered", Some("discord")) => anyhow::anyhow!(
            "form #{} was already answered from Discord; this answer was not sent",
            f.id
        ),
        ("answered", _) => anyhow::anyhow!(
            "form #{} was already answered; this answer was not sent",
            f.id
        ),
        _ => anyhow::anyhow!("form #{} was withdrawn; this answer was not sent", f.id),
    }
}

/// The user's submission: stores the answers and hands them to the bot's main thread as system input, which
/// starts a bot turn. Answers to unknown questions are dropped; a single-choice question keeps one option.
/// Every question needs an answer (an option or text in its free-text field); otherwise nothing is stored
/// and the error names the unanswered questions. The answer is checked against the questions it was read
/// with: if the bot added or replaced questions in between, it is refused and the form stays open.
/// The first answer wins: a form that is no longer open (answered, withdrawn) refuses it. Other open forms
/// for the same queue entry are withdrawn in the same transaction, so they cannot be answered as well.
pub fn answer(core: &Arc<Core>, id: i64, answers: &[Answer]) -> anyhow::Result<Form> {
    answer_via(core, id, answers, None)
}

/// `answer` with where it was answered (`None` = the app, `Some("discord")`).
fn answer_via(
    core: &Arc<Core>,
    id: i64,
    answers: &[Answer],
    via: Option<&str>,
) -> anyhow::Result<Form> {
    let f = get(core, id)?;
    if f.status != "open" {
        return Err(closed_error(&f));
    }
    let mut kept = Vec::new();
    let mut missing = Vec::new();
    for q in &f.questions {
        let a = answers.iter().find(|a| a.id == q.id);
        let mut selected: Vec<String> = a
            .map(|a| a.selected.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| q.options.contains(s))
            .collect();
        if !q.multi {
            selected.truncate(1);
        }
        let other: String = a.map(|a| a.other.trim()).unwrap_or_default().into();
        if selected.is_empty() && other.is_empty() {
            missing.push(format!("`{}`", q.id));
        }
        kept.push(Answer {
            id: q.id.clone(),
            selected,
            other,
        });
    }
    anyhow::ensure!(
        missing.is_empty(),
        "form #{id}: answer every question; not answered: {}",
        missing.join(", ")
    );
    let now = now_ms();
    let siblings = core.db.with(|c| {
        let tx = c.transaction()?;
        // Read again under the transaction: closed meanwhile, or the bot changed the questions.
        let cur = get_in(&tx, id)?;
        if cur.status != "open" || cur.questions != f.questions {
            return Ok(None);
        }
        tx.execute(
            "UPDATE user_forms SET status = 'answered', answers = ?2, closed_at = ?3, answered_via = ?4 WHERE id = ?1",
            params![id, serde_json::to_string(&kept)?, now, via],
        )?;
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
        if f.status == "open" {
            anyhow::bail!(
                "form #{id} changed while it was being answered (the bot added or replaced questions); \
                 this answer was not sent, answer the form as it is now"
            );
        }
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

/// `ask_user` answer: the bot records the user's Discord reply as the answer to its open form `id`. Allowed
/// only while the newest user message of the bot's thread came from Discord and was written after the form
/// was shown, so a bot cannot answer a form on its own. Otherwise the same as the app's answer: every
/// question needs an answer, the first answer wins, and the answers reach the bot as system input.
pub fn answer_from_discord(
    core: &Arc<Core>,
    bot_id: i64,
    id: i64,
    answers: &[Answer],
) -> anyhow::Result<Form> {
    let f = get(core, id)?;
    anyhow::ensure!(f.bot_id == bot_id, "form #{id} not found");
    if f.status != "open" {
        return Err(closed_error(&f));
    }
    let thread_id = bots::get(core, bot_id)?.thread_id;
    match thread::last_user_input(core, thread_id)? {
        Some((origin, at)) if origin == "discord" && at >= f.created_at => {}
        Some((origin, _)) if origin == "discord" => anyhow::bail!(
            "the user's last Discord message is older than form #{id}, so it cannot be its answer; \
             only record what the user wrote in Discord after the form was shown"
        ),
        _ => anyhow::bail!(
            "the user's latest message was not written in Discord; answer only records a reply from \
             Discord, the user answers in the app themselves"
        ),
    }
    answer_via(core, id, answers, Some("discord"))
}

/// `ask_user` list: the bot's unanswered forms as the bot reads them, wherever they were shown: every form
/// with its questions and options (lettered as the Discord notice shows them), then how to record a reply
/// the user gave in Discord, where there is no form.
pub fn render_unanswered(open: &[Form]) -> String {
    if open.is_empty() {
        return "You have no unanswered form.".into();
    }
    let mut out = format!("You have {} unanswered form(s):\n", open.len());
    for f in open {
        out.push_str(&format!("Form #{}", f.id));
        if !f.title.is_empty() {
            out.push_str(&format!(" \"{}\"", f.title));
        }
        out.push_str(&origin(f));
        out.push_str(":\n");
        for (n, q) in f.questions.iter().enumerate() {
            let kind = match (q.options.is_empty(), q.multi) {
                (true, _) => "free text",
                (false, true) => "one or more options",
                (false, false) => "one option",
            };
            out.push_str(&format!("{}. [{}] {} ({kind})\n", n + 1, q.id, q.question));
            for (i, o) in q.options.iter().enumerate() {
                let rec = if q.recommended.as_ref() == Some(o) {
                    " (recommended)"
                } else {
                    ""
                };
                out.push_str(&format!("   {}) {o}{rec}\n", option_letter(i)));
            }
        }
    }
    out.push_str(
        "In the app the user answers in the form. In Discord there is no form: to show one there, write it out \
         with these numbers and letters. When the user's Discord message answers a form, record it with \
         ask_user {\"action\": \"answer\", \"id\": <form>, \"answers\": [{\"id\": \"<question id>\", \"selected\": \
         [\"<option text, exactly as listed>\"], \"other\": \"<the user's own words for this question>\"}]}, then \
         confirm briefly in the chat and end your turn; the answers arrive as <system-input> and you act on them \
         then. Record only what the user said: numbers and letters refer to the questions and options above, \
         \"recommended\" means the recommended option, and words that match no option (or add a condition) go \
         into `other` verbatim. Every question needs an answer in one call: when the user answered only some, \
         record nothing yet, say which are still open and ask about them; record the whole form once they \
         replied. When several forms are open and the message does not make clear which one it answers, ask \
         which form (by its number) instead of guessing. A message that is not about a form leaves the forms \
         open.",
    );
    out
}

/// The short note beside the user's Discord message when the conversation moves there (the user wrote in
/// the app before, or never) while the bot has unanswered forms: which forms, and that `ask_user` list
/// shows them. `None` without unanswered forms.
pub fn discord_hint(core: &Core, bot_id: i64) -> Option<String> {
    let open = list(core, Some(bot_id)).ok()?;
    if open.is_empty() {
        return None;
    }
    let names: Vec<String> = open
        .iter()
        .map(|f| match f.title.as_str() {
            "" => format!("#{}", f.id),
            t => format!("#{} \"{t}\"", f.id),
        })
        .collect();
    Some(format!(
        "The user now writes from Discord, where there is no answer form. You have {} unanswered form(s): {}. \
         When the message is about them or answers one, get them with ask_user {{\"action\": \"list\"}} (it \
         shows them as Discord would and how to record a reply); otherwise reply as usual.",
        open.len(),
        names.join(", ")
    ))
}

/// The label of the `i`th option, as the Discord notice shows it: A, B, C, ...
pub fn option_letter(i: usize) -> char {
    char::from(b'A' + (i % 26) as u8)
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
        // Ann on screen: her replies to the task report stay read and out of the badge counted below.
        crate::unread::set_open(&core, Some(bot.id)).unwrap();
        crate::unread::set_focused(&core, true).unwrap();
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
            json!({"title": "Pick", "entry_id": 1, "questions": [{"id": "x", "question": "old x?"}]}),
        )
        .await;
        assert!(!err && out.starts_with("Form #1 is shown"), "{out}");
        // Asking again for the entry adds to its open form: `x` is replaced in place, `y` appended.
        let two = json!({"title": "Other title", "entry_id": 1, "questions": [q("x"), {"id": "y", "question": "y?", "options": ["a", "b"], "multi": true}]});
        let (out, err) = call(&main, "ask_user", two).await;
        assert!(
            !err && out.starts_with(
                "Appended to form #1: queue entry #1 already had it open, so no new form was shown. Added `y`. Replaced `x` (same id). The form now has 2 question(s)."
            ),
            "{out}"
        );
        let open = list(&core, None).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!((open[0].id, open[0].task_id), (1, Some(task.id)));
        assert_eq!(open[0].title, "Pick", "the shown title stays");
        let ids: Vec<_> = open[0]
            .questions
            .iter()
            .map(|q| (q.id.as_str(), q.question.as_str()))
            .collect();
        assert_eq!(ids, [("x", "x?"), ("y", "y?")]);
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
        let open = get(&core, 1).unwrap();
        let ask = |id: &str, text: &str| Ask {
            id: id.into(),
            text: text.into(),
        };
        let text = render_explain(&open, &[ask("y", " why? "), ask("x", "")]);
        assert!(
            text.starts_with("The user asks about form #1 \"Pick\" (queue entry #1, task #1 \"A\").\n- [x] x?\n  option: ")
                && text.contains("  the user asks: (nothing written) explain this question in detail\n- [y] y?\n")
                && text.contains("  the user asks: why?\n")
                && text.contains("Do not answer the form for the user"),
            "{text}"
        );
        assert!(explain(&core, 1, &[ask("x", ""), ask("nope", "")]).is_err());
        assert!(explain(&core, 1, &[]).is_err());
        assert_eq!(get(&core, 1).unwrap().status, "open");

        // Form #34: text in one question's free-text field and nothing in the other. Refused, the form stays
        // open and nothing reaches the bot; an option that is not offered does not count either.
        let partial = vec![
            Answer {
                id: "x".into(),
                other: "just text".into(),
                ..Default::default()
            },
            Answer {
                id: "y".into(),
                selected: vec!["zzz".into()],
                other: "  ".into(),
            },
        ];
        let err = format!("{:#}", answer(&core, 1, &partial).unwrap_err());
        assert!(
            err.contains("answer every question") && err.contains("`y`") && !err.contains("`x`"),
            "{err}"
        );
        assert!(
            answer(&core, 1, &answers[..1]).is_err(),
            "a missing question is unanswered"
        );
        assert_eq!(get(&core, 1).unwrap().status, "open");

        let mut answers = answers;
        answers.push(Answer {
            id: "y".into(),
            selected: vec!["b".into(), "a".into()],
            other: String::new(),
        });
        let f = answer(&core, 1, &answers).unwrap();
        assert_eq!(f.status, "answered");
        assert_eq!(f.answers.len(), 2, "unknown ids are dropped");
        assert_eq!(f.answers[0].selected, vec!["b"], "single choice keeps one");
        assert_eq!(f.answers[1].selected, vec!["b", "a"], "multi keeps all");
        let text = render_answers(&f);
        assert!(
            text.starts_with("The user answered form #1 \"Pick\" (queue entry #1, task #1 \"A\").\n- [x] x?\n  answer: b\n  other: but later\n- [y] y?\n  answer: b | a\n"),
            "{text}"
        );
        assert!(
            text.ends_with("queue {\"action\": \"resolve\", \"id\": 1}."),
            "{text}"
        );
        // The first answer wins: a second one is refused and says why.
        let err = format!("{:#}", answer(&core, 1, &answers).unwrap_err());
        assert!(
            err.contains("already answered") && err.contains("not sent"),
            "{err}"
        );
        assert!(withdraw(&core, None, 1).is_err());
        assert!(
            explain(&core, 1, &[ask("x", "")]).is_err(),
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
            !err && out.starts_with("Form #2 is shown")
                && out.contains("already answered form #1 for queue entry #1")
                && out.contains("{\"action\": \"withdraw\", \"id\": 2}"),
            "{out}"
        );
        // Asking again adds to that open form and keeps the note.
        let (out, err) = call(
            &main,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("z")]}),
        )
        .await;
        assert!(
            !err && out.starts_with("Appended to form #2: ")
                && out.contains("Added `z`.")
                && !out.contains("Replaced")
                && out.contains("already answered form #1 for queue entry #1"),
            "{out}"
        );
        assert_eq!(get(&core, 2).unwrap().questions.len(), 2);
        // The bot withdraws it; another bot cannot, and the entry does not move.
        let (out, err) = call(&theirs, "ask_user", json!({"action": "withdraw", "id": 2})).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw"})).await;
        assert!(err && out.contains("needs `id`"), "{out}");
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw", "id": 2})).await;
        assert!(
            !err && out
                == "Withdrew form #2: the user no longer sees it. Queue entry #1 is unchanged.",
            "{out}"
        );
        assert_eq!(get(&core, 2).unwrap().status, "dismissed");
        assert_eq!(reports::get(&core, 1).unwrap().status, "queued");
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw", "id": 2})).await;
        assert!(err && out.contains("already dismissed"), "{out}");
        let err = format!("{:#}", answer(&core, 2, &answers).unwrap_err());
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
        assert_eq!(withdraw(&core, None, 3).unwrap().status, "dismissed");
        let e = reports::get(&core, 1).unwrap();
        assert!(e.status == "taken" && e.taken_at.is_some());
        // A form without an entry is only closed.
        call(&main, "ask_user", json!({"questions": [q("x")]})).await;
        assert_eq!(withdraw(&core, None, 4).unwrap().status, "dismissed");

        // An answer withdraws the entry's other open forms (here one left over from before an entry kept
        // a single open form), so they cannot be answered as well.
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
                    "INSERT INTO user_forms(id, bot_id, entry_id, questions, created_at) VALUES (6, ?1, 1, ?2, 0)",
                    params![bot.id, dup],
                )?)
            })
            .unwrap();
        assert_eq!(list(&core, Some(bot.id)).unwrap().len(), 2);
        assert_eq!(answer(&core, 5, &answers).unwrap().status, "answered");
        assert_eq!(get(&core, 6).unwrap().status, "dismissed");
        let err = format!("{:#}", answer(&core, 6, &answers).unwrap_err());
        assert!(err.contains("was withdrawn"), "{err}");

        // Resolving the entry closes a form that is still open for it.
        call(
            &main,
            "ask_user",
            json!({"entry_id": 1, "questions": [q("x")]}),
        )
        .await;
        call(&main, "queue", json!({"action": "resolve", "id": 1})).await;
        assert_eq!(get(&core, 7).unwrap().status, "dismissed");
        assert!(list(&core, None).unwrap().is_empty());
    }

    fn thread_text(core: &Core, bot_id: i64) -> String {
        let thread = bots::get(core, bot_id).unwrap().thread_id;
        serde_json::to_string(&crate::thread::load_live(core, thread).unwrap().1).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_discord_reply_is_recorded_as_the_answer() {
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
        let (bot, other) = (new_bot("Yuzu"), new_bot("Bob"));
        let (main, theirs) = (
            tools::task_tools(&core, bot.id),
            tools::task_tools(&core, other.id),
        );
        assert!(
            discord_hint(&core, bot.id).is_none(),
            "no open form, no note"
        );
        let say = |text: &str, origin: &str| {
            let msg = router::Message::User {
                content: vec![router::Content::Text { text: text.into() }],
                timestamp: now_ms(),
            };
            crate::thread::append_input(&core, bot.thread_id, &msg, origin).unwrap()
        };
        // A Discord message from before the forms existed.
        let early = say("hello", "discord");
        core.db
            .with(|c| Ok(c.execute("UPDATE events SET created_at = 0 WHERE id = ?1", [early])?))
            .unwrap();
        let q = |id: &str, multi: bool| json!({"id": id, "question": format!("{id}?"), "options": ["a", "b", "c"], "recommended": "b", "multi": multi});
        call(
            &main,
            "ask_user",
            json!({"title": "Pick", "questions": [q("x", false), q("y", true)]}),
        )
        .await;
        call(
            &main,
            "ask_user",
            json!({"questions": [{"id": "z", "question": "z?"}]}),
        )
        .await;
        let answer_1 = |answers: Value| json!({"action": "answer", "id": 1, "answers": answers});
        let full = json!([
            {"id": "x", "selected": ["b"]},
            {"id": "y", "selected": ["a", "c"], "other": "c only for now"}
        ]);

        // The Discord message is older than the form: it cannot be its answer.
        let (out, err) = call(&main, "ask_user", answer_1(full.clone())).await;
        assert!(
            err && out.contains("older than form #1") && out.contains("stays open"),
            "{out}"
        );
        // The newest message was typed in the app: the user answers there, the bot cannot.
        say("in the app", "human");
        let (out, err) = call(&main, "ask_user", answer_1(full.clone())).await;
        assert!(err && out.contains("not written in Discord"), "{out}");
        assert_eq!(get(&core, 1).unwrap().status, "open");

        // A Discord message starts a turn that sees the open forms, lettered as Discord shows them.
        bots::send_user_input(
            &core,
            bot.id,
            vec![router::Content::Text {
                text: "1はB、2はAとC".into(),
            }],
            "discord",
        )
        .unwrap();
        // The conversation moved to Discord: a short note names the unanswered forms, wherever they were shown.
        eventually(|| {
            thread_text(&core, bot.id).contains(
                "You have 2 unanswered form(s): #1 \\\"Pick\\\", #2. When the message is about them",
            )
        })
        .await;
        // `list` fetches them, lettered as Discord shows them.
        let (note, err) = call(&main, "ask_user", json!({"action": "list"})).await;
        assert!(
            !err && note.starts_with("You have 2 unanswered form(s):\nForm #1 \"Pick\":\n1. [x] x? (one option)\n   A) a\n   B) b (recommended)\n   C) c\n2. [y] y? (one or more options)\n")
                && note.contains("Form #2:\n1. [z] z? (free text)\n")
                && note.contains("ask which form"),
            "{note}"
        );
        // Further Discord messages add no note: the conversation is already there.
        bots::send_user_input(
            &core,
            bot.id,
            vec![router::Content::Text {
                text: "ちょっと待って".into(),
            }],
            "discord",
        )
        .unwrap();
        eventually(|| thread_text(&core, bot.id).contains("ちょっと待って")).await;
        eventually(|| bots::get(&core, bot.id).unwrap().status != "thinking").await;
        assert_eq!(
            thread_text(&core, bot.id)
                .matches("now writes from Discord")
                .count(),
            1
        );
        let notice = crate::discord::render_form_notice(&get(&core, 1).unwrap(), i18n::Lang::Ja);
        assert!(
            notice.starts_with("質問が届いています (フォーム #1): Pick\n\n**1.** x?\n  A) a\n  B) b (おすすめ)\n  C) c\n\n**2.** y? (複数選べます)\n")
                && notice.contains("言葉で返事をすれば回答になります"),
            "{notice}"
        );

        // Another bot's form is not found; a partial answer records nothing and the form stays open.
        let (out, err) = call(&theirs, "ask_user", answer_1(full.clone())).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(
            &main,
            "ask_user",
            answer_1(json!([{"id": "x", "selected": ["b"]}])),
        )
        .await;
        assert!(
            err && out.contains("answer every question")
                && out.contains("`y`")
                && out.contains("stays open"),
            "{out}"
        );
        assert_eq!(get(&core, 1).unwrap().status, "open");

        let (out, err) = call(&main, "ask_user", answer_1(full.clone())).await;
        assert!(
            !err && out.starts_with("Recorded the user's reply as the answer to form #1"),
            "{out}"
        );
        let f = get(&core, 1).unwrap();
        assert_eq!(
            (f.status.as_str(), f.via.as_deref()),
            ("answered", Some("discord"))
        );
        assert_eq!(f.answers[1].selected, vec!["a", "c"]);
        assert_eq!(f.answers[1].other, "c only for now");
        eventually(|| {
            thread_text(&core, bot.id).contains(
                "The user answered form #1 \\\"Pick\\\" in Discord (you recorded their reply",
            )
        })
        .await;
        // The first answer wins, here too.
        let (out, err) = call(&main, "ask_user", answer_1(full)).await;
        assert!(
            err && out.contains("already answered from Discord") && out.contains("closed already"),
            "{out}"
        );

        // Form #2 is answered in the app while the bot handles the Discord reply: the bot's answer is refused.
        let z = vec![Answer {
            id: "z".into(),
            other: "in the app".into(),
            ..Default::default()
        }];
        assert_eq!(answer(&core, 2, &z).unwrap().via, None);
        say("z: later", "discord");
        let (out, err) = call(
            &main,
            "ask_user",
            json!({"action": "answer", "id": 2, "answers": [{"id": "z", "other": "later"}]}),
        )
        .await;
        assert!(
            err && out.contains("form #2 was already answered;") && out.contains("closed already"),
            "{out}"
        );
        assert_eq!(get(&core, 2).unwrap().answers[0].other, "in the app");
        assert!(discord_hint(&core, bot.id).is_none());
        let (out, _) = call(&main, "ask_user", json!({"action": "list"})).await;
        assert_eq!(out, "You have no unanswered form.");
        let (out, err) = call(&main, "ask_user", json!({"action": "answer"})).await;
        assert!(err && out.contains("needs `id`"), "{out}");
    }
}
