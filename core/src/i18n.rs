//! OWNER: StatsNotify. Strings Rust shows to the user (OS notifications, Discord embeds, the tray
//! menu) in the UI language. Errors, prompts, tool descriptions and system inputs stay in English.
//!
//! Every [`Msg`] arm matches on [`Lang`] without a wildcard, so a message missing one language does not compile.
//! The language is read per message from the `ui_language` setting, so a change applies without a reload.

use crate::Core;

pub const LANG_KEY: &str = "ui_language";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Ja,
    En,
}

/// The UI language: `ui_language` when it is `ja` or `en`, else (`system` or unset) the OS language.
pub fn lang(core: &Core) -> Lang {
    let pref = core.db.setting::<String>(LANG_KEY).ok().flatten();
    match pref.as_deref() {
        Some("ja") => Lang::Ja,
        Some("en") => Lang::En,
        _ => system_lang(),
    }
}

/// The first preferred language of the OS, as the webview's `navigator.languages[0]` sees it.
/// Read on every call (notifications are rare and `defaults` takes a few ms), so an OS change applies too.
#[cfg(not(test))]
pub fn system_lang() -> Lang {
    from_tag(&os_language().unwrap_or_default())
}

/// Tests do not depend on the machine's language.
#[cfg(test)]
pub fn system_lang() -> Lang {
    Lang::En
}

fn from_tag(tag: &str) -> Lang {
    if tag.trim().to_ascii_lowercase().starts_with("ja") {
        Lang::Ja
    } else {
        Lang::En
    }
}

/// macOS: the first entry of `AppleLanguages` (a GUI app gets no `LANG`). Elsewhere: `LC_ALL`, `LC_MESSAGES`, `LANG`.
#[cfg(not(test))]
fn os_language() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
            .ok()?;
        first_apple_language(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(target_os = "macos"))]
    {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
    }
}

/// `(\n    "ja-JP",\n    "en-JP"\n)` -> `ja-JP`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn first_apple_language(plist: &str) -> Option<String> {
    plist
        .lines()
        .map(|l| l.trim().trim_end_matches(',').trim_matches('"').trim())
        .find(|l| !l.is_empty() && *l != "(" && *l != ")")
        .map(str::to_owned)
}

/// The separator of a metadata row (`t.common.sep` in the UI).
pub fn sep(lang: Lang) -> &'static str {
    match lang {
        Lang::Ja => "　",
        Lang::En => " · ",
    }
}

/// A wait until a reset: `3d 4h`, `2h 05m`, `12m` (`3日4時間`, `2時間5分`, `12分`).
pub fn wait(lang: Lang, ms: i64) -> String {
    let m = ms / 60_000;
    let (d, h, min) = (m / 1440, m % 1440 / 60, m % 60);
    match lang {
        Lang::Ja if m >= 1440 => format!("{d}日{h}時間"),
        Lang::Ja if m >= 60 => format!("{}時間{min}分", m / 60),
        Lang::Ja => format!("{m}分"),
        Lang::En if m >= 1440 => format!("{d}d {h}h"),
        Lang::En if m >= 60 => format!("{}h {min:02}m", m / 60),
        Lang::En => format!("{m}m"),
    }
}

/// Which budget ran out.
#[derive(Clone, Copy, Debug)]
pub enum BudgetScope {
    Daily,
    Monthly,
}

impl BudgetScope {
    /// `stats::BudgetStatus::scope`: `daily` | `monthly`.
    pub fn from_stats(scope: &str) -> Self {
        match scope {
            "daily" => Self::Daily,
            _ => Self::Monthly,
        }
    }
}

/// One user facing string. Add a variant, then both language arms in [`Msg::text`].
#[derive(Clone, Debug)]
pub enum Msg<'a> {
    // notify.rs
    TestTitle,
    TestBody,
    BudgetExceeded(BudgetScope),
    /// Body of the stats budget alert.
    BudgetSpent {
        spent: f64,
        limit: f64,
    },
    QuotaExhausted {
        provider: &'a str,
        window: &'a str,
    },
    QuotaLow {
        provider: &'a str,
        window: &'a str,
    },
    /// `pct` is 0..100; `resets` is the wait and the ISO time when the reset is ahead.
    QuotaUsed {
        pct: f64,
        resets: Option<(&'a str, &'a str)>,
    },
    /// Body of the notice when a turn starts waiting for a usage limit: `resumes` is the wait and the ISO
    /// time of the retry when the reset is known, else it retries every `retry`.
    LimitWait {
        resumes: Option<(&'a str, &'a str)>,
        retry: &'a str,
    },
    // target_size.rs
    TargetSizeTitle {
        repo: &'a str,
    },
    TargetSizeBody {
        path: &'a str,
        gb: f64,
        limit_gb: f64,
    },
    DiscordOpen,
    // bots.rs
    /// The end of a bot reply notification whose turn stopped on an error (`unread.rs`).
    BotStopped,
    // routines.rs
    RoutineTitle {
        bot: &'a str,
        id: i64,
    },
    /// `error` stays English.
    RoutineCouldNotStart {
        error: &'a str,
    },
    RoutineNoText,
    RoutineEndedEarly,
    RoutineStillRunning,
    BotFallbackName {
        id: i64,
    },
    // reports.rs
    ReportQueue,
    ReportDecisions {
        n: usize,
    },
    /// Added to a report card's explanation: the task's branch was not merged. `list` = one Markdown list
    /// line per file outside the task's scope.
    ScopeHeld {
        list: &'a str,
    },
    ScopeKind(crate::scope::Kind),
    ScopeQuestion,
    /// The first option: `reports::scope_answer` reads it as the go-ahead.
    ScopeAccept,
    ScopeSendBack,
    ScopeReason,
    // forms.rs
    /// The user's 「質問を送る」 on a report card, as their message to the bot: the heading. `task` = the
    /// report's task (id, title), None for the bot's own report.
    FormAskHead {
        report: i64,
        task: Option<(i64, &'a str)>,
    },
    /// One asked question in that message; `text` empty = just explain it.
    FormAskItem {
        question: &'a str,
        text: &'a str,
    },
    // projects.rs
    ProjectRegistered {
        name: &'a str,
    },
    /// Body: where, and whether `git init` made the repository.
    ProjectRegisteredAt {
        path: &'a str,
        initialized: bool,
    },
    // discord.rs
    /// First DM after the bot joined a server with the user.
    DiscordHello {
        name: &'a str,
    },
    /// The turn failed; details stay in the app.
    DiscordTurnFailed,
    /// `n` images were not passed on: the model takes no images (`unsupported`) or they could not be read.
    DiscordImagesSkipped {
        n: usize,
        unsupported: bool,
    },
    /// Caption of a reply sent as a file because it is too long for messages.
    DiscordLongReply,
    /// `n` attachments (images, embedded files) of a reply could not be uploaded (no Attach Files
    /// permission, too large).
    DiscordImagesNotSent {
        n: usize,
    },
    /// A file the reply embeds (`![[path]]`) does not exist (or the path is not absolute).
    DiscordEmbedMissing {
        path: &'a str,
    },
    /// A file the reply embeds is too large to show.
    DiscordEmbedTooLarge {
        path: &'a str,
    },
    /// A file the reply embeds is not text.
    DiscordEmbedNotText {
        path: &'a str,
    },
    /// After the recommended option of a question in the Discord form notice.
    DiscordRecommended,
    /// After a question of the Discord form notice that takes several options.
    DiscordMulti,
    /// How to answer the form from Discord: reply in words.
    DiscordFormFooter,
    /// A quick form (`ask_user`) opened; its questions follow.
    DiscordFormWaiting {
        id: i64,
        title: &'a str,
    },
    /// A report card arrived; its explanation and questions follow. `task` None = the bot's own report.
    DiscordReportWaiting {
        id: i64,
        task: Option<&'a str>,
    },
    // slash.rs: answers to built-in commands sent from Discord
    SlashCompacted,
    SlashNothingToCompact,
    SlashConsolidated {
        merged: usize,
        rewritten: usize,
        demoted: usize,
        promoted: usize,
    },
    /// The command opens a screen of the app.
    SlashAppOnly {
        name: &'a str,
    },
    // slash/tool.rs: `/tool`'s answers. `names` are joined with ", "; "" is an empty list.
    ToolInEffect {
        names: &'a str,
    },
    ToolUnlimited,
    ToolNarrowedBy,
    ToolScopeList {
        scope: &'a str,
        names: &'a str,
    },
    ToolScopeNoList {
        scope: &'a str,
    },
    /// `fresh`: the scope had no list.
    ToolAdded {
        scope: &'a str,
        names: &'a str,
        fresh: bool,
    },
    /// `empty`: the list is empty now.
    ToolRemoved {
        scope: &'a str,
        names: &'a str,
        empty: bool,
    },
    ToolReset {
        scope: &'a str,
    },
    ToolAllEverywhere,
    ToolChannelWarning {
        names: &'a str,
    },
    ToolUnknownKind {
        kind: &'a str,
        known: &'a str,
    },
    ToolUnknownName {
        name: &'a str,
        known: &'a str,
    },
    ToolUsage,
    // src-tauri shell.rs
    TrayShow,
    TrayQuit,
}

impl Msg<'_> {
    pub fn text(&self, lang: Lang) -> String {
        use Lang::*;
        use Msg::*;
        match *self {
            TestTitle => match lang {
                Ja => "IOTI のテスト通知".into(),
                En => "IOTI test notification".into(),
            },
            TestBody => match lang {
                Ja => "この通知が見えていれば、通知は届いています。".into(),
                En => "If you can read this, notifications work.".into(),
            },
            BudgetExceeded(scope) => match (lang, scope) {
                (Ja, BudgetScope::Daily) => "1日の予算を超えました".into(),
                (Ja, BudgetScope::Monthly) => "1か月の予算を超えました".into(),
                (En, BudgetScope::Daily) => "Budget exceeded: daily".into(),
                (En, BudgetScope::Monthly) => "Budget exceeded: monthly".into(),
            },
            BudgetSpent { spent, limit } => match lang {
                Ja => format!("使用額 ${spent:.2} / ${limit:.2}"),
                En => format!("${spent:.2} spent of ${limit:.2}"),
            },
            QuotaExhausted { provider, window } => match lang {
                Ja => format!("上限に到達: {provider} {window}"),
                En => format!("Limit reached: {provider} {window}"),
            },
            TargetSizeTitle { repo } => match lang {
                Ja => format!("{repo} の target が大きくなっています"),
                En => format!("{repo}'s target is getting large"),
            },
            TargetSizeBody { path, gb, limit_gb } => match lang {
                Ja => format!(
                    "{path} が {gb:.1}GB あります (しきい値 {limit_gb:.0}GB)。ビルドが止まっているときに cargo clean してください"
                ),
                En => format!(
                    "{path} is {gb:.1}GB (limit {limit_gb:.0}GB). Run cargo clean while no build is running"
                ),
            },
            QuotaLow { provider, window } => match lang {
                Ja => format!("サブスク枠の残りわずか: {provider} {window}"),
                En => format!("Quota low: {provider} {window}"),
            },
            QuotaUsed { pct, resets } => match (lang, resets) {
                (Ja, None) => format!("{pct:.0}% 使用"),
                (Ja, Some((wait, at))) => format!("{pct:.0}% 使用、{wait}後に回復 ({at})"),
                (En, None) => format!("{pct:.0}% used"),
                (En, Some((wait, at))) => format!("{pct:.0}% used, resets in {wait} ({at})"),
            },
            LimitWait { resumes, retry } => match (lang, resumes) {
                (Ja, Some((wait, at))) => {
                    format!("制限で止まった作業は {wait}後 ({at}) に自動で再開します")
                }
                (Ja, None) => format!("リセット時刻が不明なため、{retry}ごとに再試行します"),
                (En, Some((wait, at))) => {
                    format!("Work held by the limit resumes by itself in {wait} ({at})")
                }
                (En, None) => format!("Reset time unknown: retrying every {retry}"),
            },
            DiscordOpen => match lang {
                Ja => "開く".into(),
                En => "Open".into(),
            },
            BotStopped => match lang {
                Ja => "エラーで止まりました。".into(),
                En => "Stopped on an error.".into(),
            },
            RoutineTitle { bot, id } => match lang {
                Ja => format!("{bot}: ルーティン #{id}"),
                En => format!("{bot}: routine #{id}"),
            },
            RoutineCouldNotStart { error } => match lang {
                Ja => format!("開始できませんでした: {error}"),
                En => format!("Could not start: {error}"),
            },
            RoutineNoText => match lang {
                Ja => "テキストの返答なしで終わりました。".into(),
                En => "Finished without a text reply.".into(),
            },
            RoutineEndedEarly => match lang {
                Ja => "返答の前にターンが終わりました (中断か失敗)。".into(),
                En => "The turn ended before replying (interrupted or failed).".into(),
            },
            RoutineStillRunning => match lang {
                Ja => "30 分たってもまだ実行中です。".into(),
                En => "Still running after 30 minutes.".into(),
            },
            BotFallbackName { id } => match lang {
                Ja => format!("ボット {id}"),
                En => format!("Bot {id}"),
            },
            ReportQueue => match lang {
                Ja => "判断待ちの報告".into(),
                En => "report waiting for you".into(),
            },
            ReportDecisions { n } => match lang {
                Ja => format!("報告のキューで判断 {n} 件が待っています。"),
                En => format!(
                    "{n} decision{} waiting in the report queue.",
                    if n == 1 { "" } else { "s" }
                ),
            },
            ScopeHeld { list } => match lang {
                Ja => format!(
                    "このタスクのブランチは、指示で決めた「変えてよい範囲」の外のファイルを変えているため、取り込みを止めています。\n\n{list}"
                ),
                En => format!(
                    "This task's branch changes files outside the scope its instruction set, so it was not merged.\n\n{list}"
                ),
            },
            ScopeKind(kind) => {
                use crate::scope::Kind::*;
                match (lang, kind) {
                    (Ja, Added) => "追加",
                    (Ja, Modified) => "変更",
                    (Ja, Deleted) => "削除",
                    (En, Added) => "added",
                    (En, Modified) => "changed",
                    (En, Deleted) => "deleted",
                }
                .into()
            }
            ScopeQuestion => match lang {
                Ja => "範囲の外の変更を取り込みますか。".into(),
                En => "Merge the changes outside the scope?".into(),
            },
            ScopeAccept => match lang {
                Ja => "取り込む".into(),
                En => "Merge them".into(),
            },
            ScopeSendBack => match lang {
                Ja => "取り込まずにタスクへ戻して直させる".into(),
                En => "Do not merge; send the task back to undo them".into(),
            },
            ScopeReason => match lang {
                Ja => "指示した範囲に入っていない変更です。取り込むと、上のファイルの変更がそのまま既定のブランチに入ります。戻すと、タスクが範囲の外の変更を取り消してから、もう一度取り込みを試します。".into(),
                En => "These changes are not in the scope the instruction set. Merging puts them into the default branch as they are. Sending the task back makes it undo them and try the merge again.".into(),
            },
            FormAskHead {
                report,
                task: Some((id, title)),
            } => match lang {
                Ja => format!("タスク #{id}「{title}」の報告 #{report} について質問です。"),
                En => format!("A question about report #{report} of task #{id} \"{title}\":"),
            },
            FormAskHead { report, task: None } => match lang {
                Ja => format!("報告 #{report} について質問です。"),
                En => format!("A question about report #{report}:"),
            },
            FormAskItem { question, text: "" } => match lang {
                Ja => format!("- 「{question}」: 詳しく説明してください。"),
                En => format!("- \"{question}\": please explain this in detail."),
            },
            FormAskItem { question, text } => match lang {
                Ja => format!("- 「{question}」: {text}"),
                En => format!("- \"{question}\": {text}"),
            },
            ProjectRegistered { name } => match lang {
                Ja => format!("project {name} を登録しました"),
                En => format!("Registered project {name}"),
            },
            ProjectRegisteredAt { path, initialized } => match (lang, initialized) {
                (Ja, false) => format!("{path} で登録しました。"),
                (Ja, true) => format!(
                    "{path} で登録しました。git のリポジトリではなかったので、git init して最初の commit を作りました。"
                ),
                (En, false) => format!("Registered at {path}."),
                (En, true) => format!(
                    "Registered at {path}. It was not a git repository, so git init ran and made a first commit."
                ),
            },
            TrayShow => match lang {
                Ja => "IOTI を表示".into(),
                En => "Show IOTI".into(),
            },
            TrayQuit => match lang {
                Ja => "終了".into(),
                En => "Quit".into(),
            },
            DiscordHello { name } => match lang {
                Ja => format!(
                    "{name} です。IOTI とつながりました。ここに書いたことは、アプリの {name} との会話にそのまま入ります。返事ができるのは Mac で IOTI が起動している間だけです。"
                ),
                En => format!(
                    "This is {name}, now connected to IOTI. What you write here goes into the same conversation as {name} in the app. I can answer only while IOTI is running on the Mac."
                ),
            },
            DiscordTurnFailed => match lang {
                Ja => "エラーで止まりました。くわしくはアプリで確認してください。".into(),
                En => "Stopped on an error. See the app for details.".into(),
            },
            DiscordImagesSkipped { n, unsupported } => match (lang, unsupported) {
                (Ja, true) => {
                    format!(
                        "今のモデルは画像を読めないので、画像 {n} 枚は渡さずに文章だけ送りました。"
                    )
                }
                (Ja, false) => format!("画像 {n} 枚を読み込めなかったので、文章だけ送りました。"),
                (En, true) => format!(
                    "The current model cannot read images, so {} left out and only the text was sent.",
                    if n == 1 {
                        "1 image was".to_string()
                    } else {
                        format!("{n} images were")
                    }
                ),
                (En, false) => format!(
                    "{} not be read, so only the text was sent.",
                    if n == 1 {
                        "1 image could".to_string()
                    } else {
                        format!("{n} images could")
                    }
                ),
            },
            DiscordLongReply => match lang {
                Ja => "返事が長いので、全文をファイルにしました。".into(),
                En => "The reply is long, so the full text is in the file.".into(),
            },
            DiscordImagesNotSent { n } => match lang {
                Ja => format!("添付 {n} 件は Discord に送れませんでした。"),
                En if n == 1 => "1 attachment could not be sent to Discord.".into(),
                En => format!("{n} attachments could not be sent to Discord."),
            },
            DiscordEmbedMissing { path } => match lang {
                Ja => format!("ファイルがありません: `{path}`"),
                En => format!("File not found: `{path}`"),
            },
            DiscordEmbedTooLarge { path } => match lang {
                Ja => format!("大きすぎて表示できません: `{path}`"),
                En => format!("Too large to show: `{path}`"),
            },
            DiscordEmbedNotText { path } => match lang {
                Ja => format!("テキストのファイルではありません: `{path}`"),
                En => format!("Not a text file: `{path}`"),
            },
            DiscordRecommended => match lang {
                Ja => " (おすすめ)".into(),
                En => " (recommended)".into(),
            },
            DiscordMulti => match lang {
                Ja => " (複数選べます)".into(),
                En => " (pick one or more)".into(),
            },
            DiscordFormFooter => match lang {
                Ja => "ここに言葉で返事をすれば回答になります。例: 「1はB、2はおすすめで」。一部だけ答えた場合は残りを聞き返します。アプリの回答フォームでも答えられます。".into(),
                En => "Reply here in your own words to answer, e.g. \"1: B, 2: as recommended\". If you answer only some questions, I ask about the rest. You can also answer in the app's answer form.".into(),
            },
            SlashCompacted => match lang {
                Ja => "会話を圧縮しました。".into(),
                En => "Compacted the conversation.".into(),
            },
            SlashNothingToCompact => match lang {
                Ja => "圧縮する会話がありません。".into(),
                En => "There is nothing to compact.".into(),
            },
            SlashConsolidated {
                merged,
                rewritten,
                demoted,
                promoted,
            } => match lang {
                Ja => format!(
                    "記憶を統合しました。統合 {merged}、書き換え {rewritten}、降格 {demoted}、昇格 {promoted}。"
                ),
                En => format!(
                    "Consolidated the memory: {merged} merged, {rewritten} rewritten, {demoted} demoted, {promoted} promoted."
                ),
            },
            SlashAppOnly { name } => match lang {
                Ja => format!("/{name} はアプリの画面を開くコマンドなので、アプリで使ってください。"),
                En => format!("/{name} opens a screen of the app; use it there."),
            },
            ToolInEffect { names: "" } => match lang {
                Ja => "この会話で使えるツールはありません。".into(),
                En => "This conversation has no tools.".into(),
            },
            ToolInEffect { names } => match lang {
                Ja => format!("この会話で使えるツール: {names}"),
                En => format!("Tools of this conversation: {names}"),
            },
            ToolUnlimited => match lang {
                Ja => "この会話が見る範囲には、どれもツールの一覧がありません (制限なし)。".into(),
                En => "No scope this conversation sees has a tool list (no limit).".into(),
            },
            ToolNarrowedBy => match lang {
                Ja => "次の範囲の一覧で絞っています。".into(),
                En => "Narrowed by the lists of these scopes:".into(),
            },
            ToolScopeList { scope, names: "" } => match lang {
                Ja => format!("{scope} の一覧は空で、何も許しません。"),
                En => format!("The list of {scope} is empty: it allows nothing."),
            },
            ToolScopeList { scope, names } => match lang {
                Ja => format!("{scope} の一覧: {names}"),
                En => format!("The list of {scope}: {names}"),
            },
            ToolScopeNoList { scope } => match lang {
                Ja => format!("{scope} には一覧がなく、制限していません。"),
                En => format!("{scope} has no list: no limit."),
            },
            ToolAdded {
                scope,
                names,
                fresh,
            } => {
                let mut t = match lang {
                    Ja => format!("{scope} の一覧に {names} を足しました。"),
                    En => format!("Added {names} to the list of {scope}."),
                };
                if fresh {
                    t.push_str(match lang {
                        Ja => "この範囲には一覧がなかったので、一覧はこの名前だけになり、ほかのツールはこの範囲で使えなくなりました。",
                        En => " The scope had no list, so the list holds these names only and the other tools are no longer allowed there.",
                    });
                }
                t
            }
            ToolRemoved {
                scope,
                names,
                empty,
            } => {
                let mut t = match lang {
                    Ja => format!("{scope} の一覧から {names} を消しました。"),
                    En => format!("Removed {names} from the list of {scope}."),
                };
                if empty {
                    t.push_str(&match lang {
                        Ja => format!("一覧が空になり、この範囲では何も使えません。制限しない状態に戻すには /tool {scope} reset と打ってください。"),
                        En => format!(" The list is empty: nothing is allowed there. /tool {scope} reset lifts the limit."),
                    });
                }
                t
            }
            ToolReset { scope } => match lang {
                Ja => format!("{scope} の一覧をなくし、制限しない状態に戻しました。"),
                En => format!("Removed the list of {scope}: no limit."),
            },
            ToolAllEverywhere => match lang {
                Ja => "all の一覧は、どこから打っても全部の会話に効きます。".into(),
                En => "The list of all applies to every conversation, wherever it is typed.".into(),
            },
            ToolChannelWarning { names } => match lang {
                Ja => format!("このチャンネルで話せる人は全員、{names} を使えるようになりました。"),
                En => format!("Everyone who can talk in this channel can now use {names}."),
            },
            ToolUnknownKind { kind, known } => match lang {
                Ja => format!("範囲の種類 {kind} はありません。ある種類: {known}"),
                En => format!("There is no scope kind {kind}. The kinds: {known}"),
            },
            ToolUnknownName { name, known } => match lang {
                Ja => format!("ツール {name} はありません。あるツール: {known}"),
                En => format!("There is no tool {name}. The tools: {known}"),
            },
            ToolUsage => match lang {
                Ja => "使い方: /tool で今のツールを見る。/tool add <名前> と /tool remove <名前> でこの会話の一覧を変える。範囲を選ぶときは /tool <種類> <番号> add <名前> のように前に書く (all は番号を省ける)。/tool <種類> <番号> reset で一覧をなくす。".into(),
                En => "Usage: /tool shows the tools. /tool add <name> and /tool remove <name> change this conversation's list. Put a scope in front to pick it, as in /tool <kind> <id> add <name> (all needs no id). /tool <kind> <id> reset removes the list.".into(),
            },
            DiscordFormWaiting { id, title: "" } => match lang {
                Ja => format!("質問が届いています (フォーム #{id})"),
                En => format!("A question is waiting (form #{id})"),
            },
            DiscordFormWaiting { id, title } => match lang {
                Ja => format!("質問が届いています (フォーム #{id}): {title}"),
                En => format!("A question is waiting (form #{id}): {title}"),
            },
            DiscordReportWaiting {
                id,
                task: Some(task),
            } => match lang {
                Ja => format!("タスク {task} から判断のお願いが届きました (報告 #{id})。"),
                En => format!("Task {task} needs your decision (report #{id})."),
            },
            DiscordReportWaiting { id, task: None } => match lang {
                Ja => format!("判断のお願いです (報告 #{id})。"),
                En => format!("This needs your decision (report #{id})."),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Msg<'static>> {
        use Msg::*;
        let scopes = [BudgetScope::Daily, BudgetScope::Monthly];
        let mut v: Vec<Msg<'static>> = scopes.into_iter().map(BudgetExceeded).collect();
        v.extend([
            TestTitle,
            TestBody,
            BudgetSpent {
                spent: 1.0,
                limit: 2.0,
            },
            QuotaExhausted {
                provider: "anthropic",
                window: "5h",
            },
            QuotaLow {
                provider: "anthropic",
                window: "5h",
            },
            QuotaUsed {
                pct: 91.0,
                resets: None,
            },
            QuotaUsed {
                pct: 91.0,
                resets: Some(("2h 05m", "2026-01-01T10:00")),
            },
            LimitWait {
                resumes: None,
                retry: "10m",
            },
            LimitWait {
                resumes: Some(("2h 05m", "2026-01-01T10:00")),
                retry: "10m",
            },
            TargetSizeTitle { repo: "r" },
            TargetSizeBody {
                path: "/p/target",
                gb: 21.5,
                limit_gb: 20.0,
            },
            DiscordOpen,
            BotStopped,
            RoutineTitle { bot: "Ann", id: 2 },
            RoutineCouldNotStart { error: "boom" },
            RoutineNoText,
            RoutineEndedEarly,
            RoutineStillRunning,
            BotFallbackName { id: 4 },
            ReportQueue,
            ReportDecisions { n: 2 },
            ScopeHeld { list: "- x\n" },
            ScopeKind(crate::scope::Kind::Deleted),
            ScopeQuestion,
            ScopeAccept,
            ScopeSendBack,
            ScopeReason,
            FormAskHead {
                report: 3,
                task: Some((5, "t")),
            },
            FormAskHead {
                report: 3,
                task: None,
            },
            FormAskItem {
                question: "q",
                text: "",
            },
            FormAskItem {
                question: "q",
                text: "why?",
            },
            ProjectRegistered { name: "p" },
            ProjectRegisteredAt {
                path: "/Users/u/p",
                initialized: false,
            },
            ProjectRegisteredAt {
                path: "/Users/u/p",
                initialized: true,
            },
            DiscordHello { name: "Ann" },
            DiscordTurnFailed,
            DiscordImagesSkipped {
                n: 2,
                unsupported: true,
            },
            DiscordImagesSkipped {
                n: 1,
                unsupported: false,
            },
            DiscordLongReply,
            DiscordImagesNotSent { n: 1 },
            DiscordImagesNotSent { n: 3 },
            DiscordEmbedMissing { path: "/a.md" },
            DiscordEmbedTooLarge { path: "/a.md" },
            DiscordEmbedNotText { path: "/a.md" },
            DiscordRecommended,
            DiscordMulti,
            DiscordFormFooter,
            DiscordReportWaiting {
                id: 2,
                task: Some("#1 t"),
            },
            DiscordReportWaiting { id: 2, task: None },
            DiscordFormWaiting { id: 1, title: "t" },
            DiscordFormWaiting { id: 1, title: "" },
            SlashCompacted,
            SlashNothingToCompact,
            SlashConsolidated {
                merged: 1,
                rewritten: 2,
                demoted: 0,
                promoted: 0,
            },
            SlashAppOnly { name: "settings" },
            ToolInEffect { names: "" },
            ToolInEffect {
                names: "read, skill",
            },
            ToolUnlimited,
            ToolNarrowedBy,
            ToolScopeList {
                scope: "thread 3",
                names: "",
            },
            ToolScopeList {
                scope: "thread 3",
                names: "skill",
            },
            ToolScopeNoList { scope: "all" },
            ToolAdded {
                scope: "bot 1",
                names: "read",
                fresh: true,
            },
            ToolAdded {
                scope: "bot 1",
                names: "read",
                fresh: false,
            },
            ToolRemoved {
                scope: "bot 1",
                names: "read",
                empty: true,
            },
            ToolRemoved {
                scope: "bot 1",
                names: "read",
                empty: false,
            },
            ToolReset { scope: "all" },
            ToolAllEverywhere,
            ToolChannelWarning { names: "bash" },
            ToolUnknownKind {
                kind: "x",
                known: "all, bot",
            },
            ToolUnknownName {
                name: "x",
                known: "read",
            },
            ToolUsage,
            TrayShow,
            TrayQuit,
        ]);
        v
    }

    #[test]
    fn japanese_avoids_middle_dots_and_dashes() {
        for m in all() {
            let (ja, en) = (m.text(Lang::Ja), m.text(Lang::En));
            assert!(!ja.is_empty() && !en.is_empty(), "{m:?}");
            assert!(!ja.contains(['・', '·', '—', '–', '―', '‐']), "{m:?}: {ja}");
        }
    }

    #[test]
    fn waits() {
        assert_eq!(wait(Lang::En, 7_500_000), "2h 05m");
        assert_eq!(wait(Lang::Ja, 7_500_000), "2時間5分");
        assert_eq!(wait(Lang::Ja, 100 * 3_600_000), "4日4時間");
        assert_eq!(wait(Lang::En, 720_000), "12m");
    }

    #[test]
    fn language_tags() {
        assert_eq!(from_tag("ja-JP"), Lang::Ja);
        assert_eq!(from_tag("en-JP"), Lang::En);
        assert_eq!(from_tag(""), Lang::En);
        assert_eq!(
            first_apple_language("(\n    \"ja-JP\",\n    \"en-JP\"\n)\n").as_deref(),
            Some("ja-JP")
        );
        assert_eq!(
            first_apple_language("(\n    en,\n    ja\n)\n").as_deref(),
            Some("en")
        );
    }

    #[test]
    fn setting_overrides_the_system() {
        let dir = std::env::temp_dir().join(format!("harness-i18n-{}", std::process::id()));
        let core = Core::open_in_memory(
            dir,
            std::sync::Arc::new(ioti_router::ScriptedLlm::new([])),
            std::sync::Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap();
        assert_eq!(lang(&core), Lang::En);
        core.db.set_setting(LANG_KEY, &"ja").unwrap();
        assert_eq!(lang(&core), Lang::Ja);
        core.db.set_setting(LANG_KEY, &"system").unwrap();
        assert_eq!(lang(&core), system_lang());
    }
}
