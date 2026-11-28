//! OWNER: CoreBots. Answer forms: questions the user answers, shown in the right column's form panel.
//!
//! Two kinds. A report's form (`create_for_entry`) belongs to one report queue entry (`reports.rs`) and is
//! made with it: one question per decision, as the author wrote it. The chat shows the entry's report card
//! (the explanation) and the card opens this form in the panel; the answer goes on through
//! `reports::answered`. A quick form (`create`) is a bot's `ask_user`: questions only, no entry and no card,
//! for what must be asked right away; its answer reaches the bot as system input. Every question has options,
//! a recommendation and always a free-text field. The user's questions about a form (「質問を送る」) go to
//! the bot as the user's own message (`explain`); the form stays open.
//!
//! `open` → `answered`; `dismissed` when its entry closes without an answer (the card's 「破棄」, superseded),
//! or the user or the bot withdraws a quick form. The first close wins: an answer to a form that is no longer
//! open is refused and goes nowhere. Open forms survive a restart.
//!
//! An open form is just unanswered questions, not bound to where it was shown. Discord has no form: a report
//! card or quick form posted there shows numbered questions and lettered options (`discord.rs`), and the user
//! replies in words. When the conversation moves to Discord while forms are unanswered, a short note beside
//! the message names them (`chat_hint`); the bot fetches them with `report` or `ask_user` list
//! (`render_unanswered`), and records a reply that answers one with `report` answer (a report) or `ask_user`
//! answer (a quick form) (`answer_from_chat`), which is the app's answer with `answered_via = discord`. The
//! bot may do so only while the newest user message came from Discord after the form was shown; a partial
//! answer records nothing (the bot asks about the rest), and the first answer wins as in the app.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::events::RecvError;
use crate::i18n::{self, Lang, Msg};
use crate::{Core, CoreEvent, bots, notify, now_ms, reports, thread};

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
    /// The report queue entry the form answers; None = a quick form (`ask_user`).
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
    /// `report` answer); `None` = in the app.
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

fn insert(
    core: &Core,
    bot_id: i64,
    title: &str,
    entry_id: Option<i64>,
    task_id: Option<i64>,
    questions: &[Question],
) -> anyhow::Result<Form> {
    let id = core.db.with(|c| {
        c.execute(
            "INSERT INTO user_forms(bot_id, entry_id, task_id, title, questions, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![bot_id, entry_id, task_id, title.trim(), serde_json::to_string(questions)?, now_ms()],
        )?;
        Ok(c.last_insert_rowid())
    })?;
    let f = get(core, id)?;
    changed(core, f.id, f.bot_id, &f.status);
    Ok(f)
}

/// A bot's quick form (`ask_user`): shown in the form panel at once, with one needs_input notification. Its
/// answer reaches the bot as system input.
pub fn create(
    core: &Arc<Core>,
    bot_id: i64,
    title: &str,
    questions: &[Question],
) -> anyhow::Result<Form> {
    let f = insert(core, bot_id, title, None, None, &validate(questions)?)?;
    let lang = i18n::lang(core);
    let name = bots::get(core, bot_id).map(|b| b.name).unwrap_or_default();
    let note = crate::Notification {
        kind: crate::NotificationKind::NeedsInput,
        title: match f.title.as_str() {
            "" => name,
            t => format!("{name}: {t}"),
        },
        body: Msg::ReportDecisions {
            n: f.questions.len(),
        }
        .text(lang),
        link: Some(format!("harness://bot/{bot_id}")),
        bot_id: Some(bot_id),
    };
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let core = core.clone();
        rt.spawn(async move {
            if let Err(e) = notify::send(&core, note).await {
                tracing::warn!("form notification failed: {e:#}");
            }
        });
    }
    Ok(f)
}

/// Closes a quick form without an answer: the user's 「破棄」 (`bot_id` None, the bot is not told) or the
/// bot's `ask_user` withdraw. A report's form closes with its entry instead (`reports::dismiss`).
pub fn withdraw(core: &Core, bot_id: Option<i64>, id: i64) -> anyhow::Result<Form> {
    let f = get(core, id)?;
    anyhow::ensure!(bot_id.is_none_or(|b| b == f.bot_id), "form #{id} not found");
    anyhow::ensure!(
        f.entry_id.is_none(),
        "form #{id} belongs to report #{}: dismiss the report instead",
        f.entry_id.unwrap_or_default()
    );
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE user_forms SET status = 'dismissed', closed_at = ?2 WHERE id = ?1 AND status = 'open'",
            params![id, now_ms()],
        )?)
    })?;
    let f = get(core, id)?;
    if n == 0 {
        return Err(closed_error(&f));
    }
    changed(core, f.id, f.bot_id, &f.status);
    Ok(f)
}

/// The report card's form of a new queue entry: one question per decision, as the author wrote it. The entry
/// raises the notification.
pub(crate) fn create_for_entry(core: &Core, e: &reports::Entry) -> anyhow::Result<Form> {
    let questions: Vec<Question> = e
        .body
        .decisions
        .iter()
        .map(|d| Question {
            id: d.id.clone(),
            question: d.question.clone(),
            options: d.options.clone(),
            recommended: d.recommended.clone(),
            reason: d.reason.clone(),
            multi: d.multi,
        })
        .collect();
    insert(
        core,
        e.bot_id,
        "",
        Some(e.id),
        e.task_id,
        &validate(&questions)?,
    )
}

/// Every question of the answered form with what the user chose and wrote, one `- [id] question` block each.
pub fn render_answer_lines(f: &Form) -> String {
    let mut out = String::new();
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
    out.trim_end().to_owned()
}

/// The answers in one line (the queue entry's note): `x: a; y: b, c (later)`.
pub fn answer_summary(f: &Form) -> String {
    f.answers
        .iter()
        .map(|a| {
            let mut s = format!("{}: {}", a.id, a.selected.join(", "));
            if !a.other.is_empty() {
                s.push_str(&format!(" ({})", a.other));
            }
            s
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The task the form's report comes from, e.g. ` (task #5 "Title")`; empty for the bot's own report.
fn origin(f: &Form) -> String {
    match (f.task_id, &f.task_title) {
        (Some(t), Some(title)) => format!(" (task #{t} \"{title}\")"),
        (Some(t), None) => format!(" (task #{t})"),
        (None, _) => String::new(),
    }
}

/// One question the user ticked to ask about; `text` is what they want to know (empty: just explain it).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ask {
    pub id: String,
    #[serde(default)]
    pub text: String,
}

/// The user's 「質問を送る」: the ticked questions and what the user wrote about each go to the bot as the
/// user's own message (in the user's language), which starts one bot turn. The form stays open.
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
    let text = render_explain(&f, asks, i18n::lang(core));
    bots::send_user_input(
        core,
        f.bot_id,
        vec![ioti_router::Content::Text { text }],
        "human",
    )
}

/// The request as the user's message: a heading naming the report (and its task), then each asked
/// question (in form order) with what the user wrote about it.
pub fn render_explain(f: &Form, asks: &[Ask], lang: i18n::Lang) -> String {
    let task = f
        .task_id
        .map(|t| (t, f.task_title.as_deref().unwrap_or("")));
    let report = f.entry_id.unwrap_or(f.id);
    let mut out = Msg::FormAskHead { report, task }.text(lang);
    for q in &f.questions {
        let Some(a) = asks.iter().find(|a| a.id == q.id) else {
            continue;
        };
        out.push('\n');
        out.push_str(
            &Msg::FormAskItem {
                question: &q.question,
                text: a.text.trim(),
            }
            .text(lang),
        );
    }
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

/// The user's submission: stores the answers and passes them on (`reports::answered`: to the task, or to
/// the bot for its own report), which resolves the entry. Answers to unknown questions are dropped; a single-choice question keeps one option.
/// Every question needs an answer (an option or text in its free-text field); otherwise nothing is stored
/// and the error names the unanswered questions. The first answer wins: a form that is no longer open
/// (answered, withdrawn) refuses it.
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
    let n = core.db.with(|c| {
        Ok(c.execute(
            "UPDATE user_forms SET status = 'answered', answers = ?2, closed_at = ?3, answered_via = ?4 WHERE id = ?1 AND status = 'open'",
            params![id, serde_json::to_string(&kept)?, now_ms(), via],
        )?)
    })?;
    let f = get(core, id)?;
    if n == 0 {
        return Err(closed_error(&f));
    }
    changed(core, f.id, f.bot_id, &f.status);
    match f.entry_id {
        Some(e) => reports::answered(core, e, &f)?,
        None => bots::enqueue_system_input(
            core,
            f.bot_id,
            format!(
                "The user answered your form #{}{}{}:\n{}\nAct on them now.",
                f.id,
                match f.title.as_str() {
                    "" => String::new(),
                    t => format!(" \"{t}\""),
                },
                if via.is_some() {
                    " in Discord (you recorded their reply with ask_user answer)"
                } else {
                    ""
                },
                render_answer_lines(&f)
            ),
        )?,
    }
    Ok(f)
}

/// `report` or `ask_user` answer: the bot records the user's Discord reply as the answer to its open form
/// `id` (a report's or a quick form). Allowed only while the newest user message of the bot's thread came from Discord and
/// was written after the form was shown, so a bot cannot answer a form on its own. Otherwise the same as the
/// app's answer.
pub fn answer_from_chat(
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
        Some((origin, at)) if origin != "human" && at >= f.created_at => {
            answer_via(core, id, answers, Some(&origin))
        }
        Some((origin, _)) if origin != "human" => anyhow::bail!(
            "the user's last Discord message is older than form #{id}, so it cannot be its answer; \
             only record what the user wrote in Discord after the form was shown"
        ),
        _ => anyhow::bail!(
            "the user's latest message was not written in Discord; answer only records a reply from \
             Discord, the user answers in the app themselves"
        ),
    }
}

/// The form's questions with their options lettered as the Discord notice shows them.
pub fn render_questions(f: &Form) -> String {
    let mut out = String::new();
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
        if !q.reason.is_empty() {
            out.push_str(&format!("   reason: {}\n", q.reason));
        }
    }
    out.trim_end().to_owned()
}

/// `report` and `ask_user` list: the bot's unanswered forms as the bot reads them, wherever they were shown:
/// every form (a report's, or a quick form of `ask_user`) with its questions and options (lettered as the
/// Discord notice shows them), then how to record a reply the user gave in Discord, where there is no form.
pub fn render_unanswered(open: &[Form]) -> String {
    if open.is_empty() {
        return "You have no unanswered form.".into();
    }
    let mut out = format!("You have {} unanswered form(s):\n", open.len());
    for f in open {
        match f.entry_id {
            Some(e) => out.push_str(&format!("Report #{e}")),
            None => out.push_str(&format!("Quick form #{} (ask_user)", f.id)),
        }
        if !f.title.is_empty() {
            out.push_str(&format!(" \"{}\"", f.title));
        }
        out.push_str(&origin(f));
        out.push_str(":\n");
        out.push_str(&render_questions(f));
        out.push('\n');
    }
    out.push_str(
        "In the app the user answers in the form panel of the right column. In Discord there is no form: the \
         harness posts each report card and quick form there with these numbers and letters. When the user's \
         Discord message answers one, record it: a report with report {\"action\": \"answer\", \"id\": <report>, \
         \"answers\": [...]}, a quick form with ask_user {\"action\": \"answer\", \"id\": <form>, \"answers\": \
         [...]}, each answer {\"id\": \"<question id>\", \"selected\": [\"<option text, exactly as listed>\"], \
         \"other\": \"<the user's own words for this question>\"}. Then confirm briefly in the chat and end your \
         turn: a task's report's answers go to the task by themselves, your own report's and quick form's arrive \
         as <system-input> and you act on them then. Record only what the user said: numbers and letters refer \
         to the questions and options above, \"recommended\" means the recommended option, and words that match \
         no option (or add a condition) go into `other` verbatim. Every question needs an answer in one call: \
         when the user answered only some, record nothing yet, say which are still open and ask about them; \
         record the whole form once they replied. When several forms are open and the message does not make \
         clear which one it answers, ask which one (by its number) instead of guessing. A message that is not \
         about a form leaves the forms open.",
    );
    out
}

/// The short note beside the user's Discord message when the conversation moves there (the user wrote in
/// the app before, or never) while the bot has unanswered forms: which forms, and that `report` list
/// shows them. `None` without unanswered forms.
pub fn chat_hint(core: &Core, bot_id: i64) -> Option<String> {
    let open = list(core, Some(bot_id)).ok()?;
    if open.is_empty() {
        return None;
    }
    let names: Vec<String> = open
        .iter()
        .map(|f| match f.entry_id {
            Some(e) => format!("report #{e}"),
            None => format!("quick form #{}", f.id),
        })
        .collect();
    Some(format!(
        "The user now writes from Discord, where there is no answer form. You have {} unanswered form(s): {}. \
         When the message is about them or answers one, get them with report {{\"action\": \"list\"}} (it \
         shows them as Discord would and how to record a reply); otherwise reply as usual.",
        open.len(),
        names.join(", ")
    ))
}

/// The label of the `i`th option, as the Discord notice shows it: A, B, C, ...
pub fn option_letter(i: usize) -> char {
    char::from(b'A' + (i % 26) as u8)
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

// ---- in the chat -------------------------------------------------------------------------------------

/// Posts new report cards (explanation and form) and quick forms (`ask_user`) where the bot's main conversation is
/// while it is on an entrance (`platform::main_address`), once each. `app::register` starts it.
pub(crate) fn post_in_chat(core: &Arc<Core>) {
    let rx = core.events.subscribe();
    core.spawn(post_loop(Arc::downgrade(core), rx));
}

async fn post_loop(core: Weak<Core>, mut rx: crate::events::Receiver) {
    let mut told = HashSet::new();
    loop {
        let event = match rx.recv().await {
            Ok(e) => e,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => break,
        };
        let Some(core) = core.upgrade() else { break };
        let (bot_id, notice) = match event {
            CoreEvent::ReportChanged {
                report_id,
                bot_id,
                status,
            } if status == "queued" && told.insert(report_id) => {
                (bot_id, report_notice(&core, report_id))
            }
            CoreEvent::FormChanged {
                form_id,
                bot_id,
                status,
            } if status == "open" && told.insert(-form_id) => (bot_id, form_notice(&core, form_id)),
            _ => continue,
        };
        let (Some((platform, at)), Some(notice)) =
            (crate::platform::main_address(&core, bot_id), notice)
        else {
            continue;
        };
        tokio::spawn(async move {
            let sent = crate::platform::send_text(&core, bot_id, platform, &at, &notice).await;
            if let Err(e) = sent {
                tracing::warn!("{platform} bot {bot_id} notice: {e:#}");
            }
        });
    }
}

/// The numbered questions with lettered options, then how to answer in words.
fn form_questions(f: &Form, lang: Lang) -> String {
    let mut s = String::new();
    for (i, q) in f.questions.iter().enumerate() {
        s.push_str(&format!("\n\n**{}.** {}", i + 1, q.question.trim()));
        if q.multi && !q.options.is_empty() {
            s.push_str(&Msg::DiscordMulti.text(lang));
        }
        for (n, o) in q.options.iter().enumerate() {
            s.push_str(&format!("\n  {}) {o}", option_letter(n)));
            if q.recommended.as_ref() == Some(o) {
                s.push_str(&Msg::DiscordRecommended.text(lang));
            }
        }
    }
    s.push_str("\n\n");
    s.push_str(&Msg::DiscordFormFooter.text(lang));
    s
}

/// The report card as Discord shows it: where it comes from, the task's explanation, then its form's
/// questions numbered and lettered (the same labels the bot reads in `forms::render_unanswered`, so "1はB"
/// means the same to both), then how to answer in words.
fn report_notice(core: &Core, report_id: i64) -> Option<String> {
    let e = reports::get(core, report_id).ok()?;
    let f = get(core, e.form_id?).ok()?;
    Some(render_card_notice(&e, &f, i18n::lang(core)))
}

/// A quick form as Discord shows it: its heading, then the questions as a report card shows them. None for a
/// report's form (its card is posted instead).
fn form_notice(core: &Core, form_id: i64) -> Option<String> {
    let f = get(core, form_id).ok().filter(|f| f.entry_id.is_none())?;
    let lang = i18n::lang(core);
    let mut s = Msg::DiscordFormWaiting {
        id: f.id,
        title: &f.title,
    }
    .text(lang);
    s.push_str(&form_questions(&f, lang));
    Some(s)
}

pub(crate) fn render_card_notice(e: &reports::Entry, f: &Form, lang: Lang) -> String {
    let task = e.task_id.map(|id| match &e.task_title {
        Some(title) => format!("#{id} {title}"),
        None => format!("#{id}"),
    });
    let mut s = Msg::DiscordReportWaiting {
        id: e.id,
        task: task.as_deref(),
    }
    .text(lang);
    s.push_str("\n\n");
    s.push_str(e.body.card_text().trim());
    s.push_str(&form_questions(f, lang));
    s
}

#[cfg(test)]
mod tests {
    use ioti_router::ScriptedLlm;
    use serde_json::{Value, json};

    use super::*;
    use crate::agent::testutil::{self, eventually};
    use crate::agent::{Tool, ToolCx};
    use crate::bots::BotInput;
    use crate::reports::{Author, Body, Decision};

    const NOOP: &str = r#"{"ops":[]}"#;

    async fn call(tools: &[Arc<dyn Tool>], name: &str, args: Value) -> (String, bool) {
        let cx = ToolCx {
            thread_id: 0,
            cwd: std::env::temp_dir(),
            cancel: Default::default(),
            spill_dir: None,
            model: None,
        };
        let tool = tools.iter().find(|t| t.def().name == name).unwrap();
        let out = tool.call(args, &cx).await;
        let text = out
            .content
            .iter()
            .filter_map(|c| match c {
                ioti_router::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (text, out.is_error)
    }

    fn new_bot(core: &Arc<Core>, name: &str) -> bots::Bot {
        let input = BotInput {
            name: name.into(),
            model: "test/m".into(),
            ..Default::default()
        };
        bots::create(core, &input).unwrap()
    }

    /// The bot's own report with `x` (one option) and `y` (several); returns its form.
    fn file(core: &Arc<Core>, bot_id: i64) -> Form {
        let d = |id: &str, multi: bool| Decision {
            id: id.into(),
            question: format!("{id}?"),
            options: vec!["a".into(), "b".into(), "c".into()],
            recommended: Some("b".into()),
            multi,
            ..Default::default()
        };
        let body = Body {
            explanation: "Pick".into(),
            decisions: vec![d("x", false), d("y", true)],
            ..Default::default()
        };
        let author = Author::Bot { bot_id, into: None };
        let e = reports::submit(core, author, "report", &body, "").unwrap();
        get(core, e.form_id.unwrap()).unwrap()
    }

    fn thread_text(core: &Core, bot_id: i64) -> String {
        let thread = bots::get(core, bot_id).unwrap().thread_id;
        serde_json::to_string(&crate::thread::load_live(core, thread).unwrap().1).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn answers_are_checked_and_questions_go_to_the_bot_as_the_users_message() {
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let bot = new_bot(&core, "Ann");
        let f = file(&core, bot.id);
        assert_eq!(
            (f.entry_id, f.task_id, f.questions[1].multi),
            (Some(1), None, true)
        );

        // 「質問を送る」: the user's own message, in their language; the form stays open.
        let ask = |id: &str, text: &str| Ask {
            id: id.into(),
            text: text.into(),
        };
        let text = render_explain(&f, &[ask("y", " why? "), ask("x", "")], i18n::Lang::Ja);
        assert_eq!(
            text,
            "報告 #1 について質問です。\n- 「x?」: 詳しく説明してください。\n- 「y?」: why?"
        );
        assert!(explain(&core, f.id, &[ask("nope", "")]).is_err());
        assert!(explain(&core, f.id, &[]).is_err());
        explain(&core, f.id, &[ask("x", "")]).unwrap();
        eventually(|| {
            let thread = bots::get(&core, bot.id).unwrap().thread_id;
            crate::thread::last_user_input(&core, thread)
                .unwrap()
                .is_some_and(|(o, _)| o == "human")
        })
        .await;
        assert_eq!(get(&core, f.id).unwrap().status, "open");

        // Every question needs an answer; an option that is not offered does not count.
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
        let err = format!("{:#}", answer(&core, f.id, &partial).unwrap_err());
        assert!(
            err.contains("answer every question") && err.contains("`y`") && !err.contains("`x`"),
            "{err}"
        );
        assert_eq!(get(&core, f.id).unwrap().status, "open");
        let full = vec![
            Answer {
                id: "x".into(),
                selected: vec!["b".into(), "a".into()],
                other: " but later ".into(),
            },
            Answer {
                id: "y".into(),
                selected: vec!["b".into(), "a".into()],
                other: String::new(),
            },
            Answer {
                id: "nope".into(),
                ..Default::default()
            },
        ];
        let done = answer(&core, f.id, &full).unwrap();
        assert_eq!(done.answers.len(), 2, "unknown ids are dropped");
        assert_eq!(
            done.answers[0].selected,
            vec!["b"],
            "single choice keeps one"
        );
        assert_eq!(done.answers[1].selected, vec!["b", "a"], "multi keeps all");
        assert_eq!(
            render_answer_lines(&done),
            "- [x] x?\n  answer: b\n  other: but later\n- [y] y?\n  answer: b | a"
        );
        assert_eq!(reports::get(&core, 1).unwrap().status, "resolved");
        // The first answer wins: a second one is refused and says why.
        let err = format!("{:#}", answer(&core, f.id, &full).unwrap_err());
        assert!(
            err.contains("already answered") && err.contains("not sent"),
            "{err}"
        );
        assert!(
            explain(&core, f.id, &[ask("x", "")]).is_err(),
            "closed forms explain nothing"
        );

        // Dismissing a card closes its form.
        let g = file(&core, bot.id);
        reports::dismiss(&core, None, g.entry_id.unwrap()).unwrap();
        let err = format!("{:#}", answer(&core, g.id, &full).unwrap_err());
        assert!(err.contains("was withdrawn"), "{err}");
        assert!(list(&core, None).unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_discord_reply_is_recorded_as_the_answer() {
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let (bot, other) = (new_bot(&core, "Yuzu"), new_bot(&core, "Bob"));
        let (main, theirs) = (
            testutil::tools(&core, bot.id),
            testutil::tools(&core, other.id),
        );
        assert!(
            chat_hint(&core, bot.id).is_none(),
            "no open report, no note"
        );
        let say = |text: &str, origin: &str| {
            let msg = ioti_router::Message::User {
                content: vec![ioti_router::Content::Text { text: text.into() }],
                timestamp: now_ms(),
            };
            crate::thread::append_input(&core, bot.thread_id, &msg, origin).unwrap()
        };
        // A Discord message from before the reports existed.
        let early = say("hello", "discord");
        core.db
            .with(|c| Ok(c.execute("UPDATE events SET created_at = 0 WHERE id = ?1", [early])?))
            .unwrap();
        file(&core, bot.id);
        call(
            &main,
            "report",
            json!({"explanation": "Later", "decisions": [{"id": "z", "question": "z?"}]}),
        )
        .await;
        let answer_1 = |answers: Value| json!({"action": "answer", "id": 1, "answers": answers});
        let full = json!([
            {"id": "x", "selected": ["b"]},
            {"id": "y", "selected": ["a", "c"], "other": "c only for now"}
        ]);

        // The Discord message is older than the report: it cannot be its answer.
        let (out, err) = call(&main, "report", answer_1(full.clone())).await;
        assert!(
            err && out.contains("older than form #1") && out.contains("stays open"),
            "{out}"
        );
        // The newest message was typed in the app: the user answers there, the bot cannot.
        say("in the app", "human");
        let (out, err) = call(&main, "report", answer_1(full.clone())).await;
        assert!(err && out.contains("not written in Discord"), "{out}");
        assert_eq!(get(&core, 1).unwrap().status, "open");

        // The conversation moved to Discord: a short note names the unanswered reports.
        bots::send_user_input(
            &core,
            bot.id,
            vec![ioti_router::Content::Text {
                text: "1はB、2はAとC".into(),
            }],
            "discord",
        )
        .unwrap();
        eventually(|| {
            thread_text(&core, bot.id)
                .contains("You have 2 unanswered form(s): report #1, report #2. When the message is about them")
        })
        .await;
        let (note, err) = call(&main, "report", json!({"action": "list"})).await;
        assert!(
            !err && note.contains("You have 2 unanswered form(s):\nReport #1:\n1. [x] x? (one option)\n   A) a\n   B) b (recommended)\n   C) c\n2. [y] y? (one or more options)\n")
                && note.contains("Report #2:\n1. [z] z? (free text)")
                && note.contains("ask which one"),
            "{note}"
        );
        let e = reports::get(&core, 1).unwrap();
        let notice = render_card_notice(&e, &get(&core, 1).unwrap(), i18n::Lang::Ja);
        assert!(
            notice.starts_with("判断のお願いです (報告 #1)。\n\nPick\n\n**1.** x?\n  A) a\n  B) b (おすすめ)\n  C) c\n\n**2.** y? (複数選べます)\n")
                && notice.contains("言葉で返事をすれば回答になります"),
            "{notice}"
        );

        // Another bot's report is not found; a partial answer records nothing and the report stays open.
        let (out, err) = call(&theirs, "report", answer_1(full.clone())).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(
            &main,
            "report",
            answer_1(json!([{"id": "x", "selected": ["b"]}])),
        )
        .await;
        assert!(
            err && out.contains("answer every question")
                && out.contains("`y`")
                && out.contains("stays open"),
            "{out}"
        );
        let (out, err) = call(&main, "report", answer_1(full.clone())).await;
        assert!(
            !err && out.starts_with("Recorded the user's reply as the answer to report #1"),
            "{out}"
        );
        let f = get(&core, 1).unwrap();
        assert_eq!(
            (f.status.as_str(), f.via.as_deref()),
            ("answered", Some("discord"))
        );
        assert_eq!(f.answers[1].other, "c only for now");
        eventually(|| {
            thread_text(&core, bot.id)
                .contains("The user answered your report #1 in Discord (you recorded their reply")
        })
        .await;
        // The first answer wins, here too.
        let (out, err) = call(&main, "report", answer_1(full)).await;
        assert!(
            err && out.contains("already answered from Discord") && out.contains("closed already"),
            "{out}"
        );

        // Report #2 is answered in the app while the bot handles the Discord reply: the bot's answer is refused.
        let z = vec![Answer {
            id: "z".into(),
            other: "in the app".into(),
            ..Default::default()
        }];
        assert_eq!(answer(&core, 2, &z).unwrap().via, None);
        say("z: later", "discord");
        let (out, err) = call(
            &main,
            "report",
            json!({"action": "answer", "id": 2, "answers": [{"id": "z", "other": "later"}]}),
        )
        .await;
        assert!(
            err && out.contains("form #2 was already answered;"),
            "{out}"
        );
        assert!(chat_hint(&core, bot.id).is_none());
        let (out, _) = call(&main, "report", json!({"action": "list"})).await;
        assert_eq!(out, "No report or form is open.");
        let (out, err) = call(&main, "report", json!({"action": "answer"})).await;
        assert!(err && out.contains("needs `id`"), "{out}");
    }

    /// `ask_user`: a quick form without a report; its answer, in the app or recorded from Discord, reaches
    /// the bot as system input. The user or the bot may withdraw it.
    #[tokio::test(flavor = "multi_thread")]
    async fn quick_forms_answer_the_bot() {
        let (core, _llm, _dir) =
            testutil::core((0..20).map(|_| ScriptedLlm::text(NOOP)).collect(), 200_000);
        let (bot, other) = (new_bot(&core, "Yuzu"), new_bot(&core, "Bob"));
        let (main, theirs) = (
            testutil::tools(&core, bot.id),
            testutil::tools(&core, other.id),
        );
        let ask = |title: &str| json!({"title": title, "questions": [{"id": "x", "question": "x?", "options": ["a", "b"], "recommended": "a"}]});
        let (out, err) = call(&main, "ask_user", json!({"questions": []})).await;
        assert!(err && out.contains("nothing to ask"), "{out}");
        let (out, err) = call(&main, "ask_user", ask("Now")).await;
        assert!(
            !err && out
                .starts_with("Quick form #1 is open in the user's form panel (1 question(s))"),
            "{out}"
        );
        let f = get(&core, 1).unwrap();
        assert_eq!((f.entry_id, f.title.as_str()), (None, "Now"));
        assert!(reports::list(&core, Some(bot.id), 0).unwrap().is_empty());
        let (out, _) = call(&main, "report", json!({"action": "list"})).await;
        assert!(
            out.contains("Quick form #1 (ask_user) \"Now\":\n1. [x] x? (one option)"),
            "{out}"
        );

        // Answered in the app: the bot gets the answers as system input.
        let a = |text: &str| {
            vec![Answer {
                id: "x".into(),
                selected: vec!["b".into()],
                other: text.into(),
            }]
        };
        answer(&core, 1, &a("")).unwrap();
        eventually(|| thread_text(&core, bot.id).contains("The user answered your form #1 ")).await;

        // Recorded from Discord with ask_user answer; a report's form must go through report answer.
        call(&main, "ask_user", ask("Later")).await;
        bots::send_user_input(
            &core,
            bot.id,
            vec![ioti_router::Content::Text { text: "B".into() }],
            "discord",
        )
        .unwrap();
        // The runtime writes the input to the thread asynchronously; the check reads the thread.
        let thread_id = bots::get(&core, bot.id).unwrap().thread_id;
        eventually(|| {
            matches!(crate::thread::last_user_input(&core, thread_id), Ok(Some((o, _))) if o == "discord")
        })
        .await;
        let rec = json!({"action": "answer", "id": 2, "answers": [{"id": "x", "selected": ["b"]}]});
        let (out, err) = call(&theirs, "ask_user", rec.clone()).await;
        assert!(err && out.contains("not found"), "{out}");
        let (out, err) = call(&main, "ask_user", rec).await;
        assert!(
            !err && out.starts_with("Recorded the user's reply as the answer to quick form #2"),
            "{out}"
        );
        eventually(|| {
            thread_text(&core, bot.id)
                .contains(" in Discord (you recorded their reply with ask_user answer)")
        })
        .await;
        file(&core, bot.id);
        let report_form = reports::get(&core, 1).unwrap().form_id.unwrap();
        let (out, err) = call(
            &main,
            "ask_user",
            json!({"action": "withdraw", "id": report_form}),
        )
        .await;
        assert!(err && out.contains("dismiss the report instead"), "{out}");

        // Withdrawn by the bot, or discarded by the user: closed, nobody answers.
        call(&main, "ask_user", ask("Moot")).await;
        let (out, err) = call(&main, "ask_user", json!({"action": "withdraw", "id": 4})).await;
        assert!(!err && out.starts_with("Withdrew quick form #4"), "{out}");
        call(&main, "ask_user", ask("Drop")).await;
        assert_eq!(withdraw(&core, None, 5).unwrap().status, "dismissed");
        assert!(answer(&core, 5, &a("x")).is_err());
    }
}
