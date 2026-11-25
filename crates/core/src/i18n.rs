//! OWNER: StatsNotify. Strings Rust shows to the user (OS notifications, in-app toasts, Discord embeds, the tray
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

/// `1h 5m`, `3m 4s`, `5s` (`1時間5分`, `3分4秒`, `5秒`).
pub fn duration(lang: Lang, secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    match lang {
        Lang::Ja if h > 0 => format!("{h}時間{m}分"),
        Lang::Ja if m > 0 => format!("{m}分{s}秒"),
        Lang::Ja => format!("{s}秒"),
        Lang::En if h > 0 => format!("{h}h {m}m"),
        Lang::En if m > 0 => format!("{m}m {s}s"),
        Lang::En => format!("{s}s"),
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
pub enum BudgetScope<'a> {
    Daily,
    Monthly,
    /// A project budget seen from the stats budgets (only the id is known).
    ProjectId(i64),
    /// A project budget seen from the scheduler (the name is known).
    Project(&'a str),
}

impl BudgetScope<'_> {
    /// `stats::BudgetStatus::scope`: `daily` | `monthly`; anything else is a project.
    pub fn from_stats(scope: &str, project_id: Option<i64>) -> Self {
        match (scope, project_id) {
            ("daily", _) => Self::Daily,
            ("monthly", _) => Self::Monthly,
            (_, id) => Self::ProjectId(id.unwrap_or_default()),
        }
    }
}

/// One user facing string. Add a variant, then both language arms in [`Msg::text`].
#[derive(Clone, Debug)]
pub enum Msg<'a> {
    // notify.rs
    TestTitle,
    TestBody,
    BudgetExceeded(BudgetScope<'a>),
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
    StillWaiting {
        id: i64,
        title: &'a str,
    },
    NeedsInputFor {
        minutes: i64,
    },
    DiscordCost,
    DiscordDuration,
    DiscordOpen,
    // bots.rs
    BotFinished {
        name: &'a str,
    },
    /// `12s · $0.0123`
    BotFinishedMeta {
        secs: u64,
        cost: f64,
    },
    // worker.rs
    IssueQuestion {
        id: i64,
        title: &'a str,
    },
    IssueReviewReady {
        id: i64,
        title: &'a str,
    },
    /// `Cost $1.20 · 3m 4s · 2 files changed`
    IssueReviewMeta {
        cost: f64,
        duration: &'a str,
        files: usize,
    },
    IssueFailed {
        id: i64,
        title: &'a str,
    },
    /// `Cost $1.20 · 3 attempts`
    IssueFailedMeta {
        cost: f64,
        attempts: i64,
    },
    // issues.rs
    IssueMerged {
        id: i64,
        title: &'a str,
    },
    IssueMergedBody {
        branch: &'a str,
        into: &'a str,
        cost: f64,
    },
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
    // scheduler.rs
    ProjectHeldBody {
        spent: f64,
        limit: f64,
    },
    // reports.rs
    ReportQueue,
    ReportDecisions {
        n: usize,
    },
    // forms.rs
    AnswerForm,
    FormQuestions {
        n: usize,
    },
    // src-tauri shell.rs
    TrayShow,
    TrayQuit,
}

impl Msg<'_> {
    pub fn text(&self, lang: Lang) -> String {
        use Lang::*;
        use Msg::*;
        let sep = sep(lang);
        match *self {
            TestTitle => match lang {
                Ja => "my-harness のテスト通知".into(),
                En => "my-harness test notification".into(),
            },
            TestBody => match lang {
                Ja => "この通知が見えていれば、通知は届いています。".into(),
                En => "If you can read this, notifications work.".into(),
            },
            BudgetExceeded(scope) => match (lang, scope) {
                (Ja, BudgetScope::Daily) => "1日の予算を超えました".into(),
                (Ja, BudgetScope::Monthly) => "1か月の予算を超えました".into(),
                (Ja, BudgetScope::ProjectId(id)) => format!("プロジェクト {id} の予算を超えました"),
                (Ja, BudgetScope::Project(name)) => format!("{name} の予算を超えました"),
                (En, BudgetScope::Daily) => "Budget exceeded: daily".into(),
                (En, BudgetScope::Monthly) => "Budget exceeded: monthly".into(),
                (En, BudgetScope::ProjectId(id)) => format!("Budget exceeded: project {id}"),
                (En, BudgetScope::Project(name)) => format!("Budget exceeded: {name}"),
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
            StillWaiting { id, title } => match lang {
                Ja => format!("回答を待っています: #{id} {title}"),
                En => format!("Still waiting for you: #{id} {title}"),
            },
            NeedsInputFor { minutes } => match lang {
                Ja => format!("入力待ちが {minutes} 分続いています"),
                En => format!("Needs input for {minutes} min"),
            },
            DiscordCost => match lang {
                Ja => "費用".into(),
                En => "Cost".into(),
            },
            DiscordDuration => match lang {
                Ja => "所要時間".into(),
                En => "Duration".into(),
            },
            DiscordOpen => match lang {
                Ja => "開く".into(),
                En => "Open".into(),
            },
            BotFinished { name } => match lang {
                Ja => format!("{name} の作業が終わりました"),
                En => format!("{name} finished"),
            },
            BotFinishedMeta { secs, cost } => match lang {
                Ja => format!("{}{sep}${cost:.4}", duration(lang, secs)),
                En => format!("{secs}s{sep}${cost:.4}"),
            },
            IssueQuestion { id, title } => match lang {
                Ja => format!("質問 #{id}: {title}"),
                En => format!("Question on #{id}: {title}"),
            },
            IssueReviewReady { id, title } => match lang {
                Ja => format!("レビュー待ち #{id}: {title}"),
                En => format!("Review ready #{id}: {title}"),
            },
            IssueReviewMeta {
                cost,
                duration,
                files,
            } => match lang {
                Ja => format!("費用 ${cost:.2}{sep}{duration}{sep}{files} ファイルを変更"),
                En => format!(
                    "Cost ${cost:.2}{sep}{duration}{sep}{files} file{} changed",
                    if files == 1 { "" } else { "s" }
                ),
            },
            IssueFailed { id, title } => match lang {
                Ja => format!("失敗 #{id}: {title}"),
                En => format!("Failed #{id}: {title}"),
            },
            IssueFailedMeta { cost, attempts } => match lang {
                Ja => format!("費用 ${cost:.2}{sep}試行 {attempts} 回"),
                En => format!("Cost ${cost:.2}{sep}{attempts} attempts"),
            },
            IssueMerged { id, title } => match lang {
                Ja => format!("マージ済み #{id}: {title}"),
                En => format!("Merged #{id}: {title}"),
            },
            IssueMergedBody { branch, into, cost } => match lang {
                Ja => format!("{branch} を {into} にマージしました。費用 ${cost:.2}。"),
                En => format!("{branch} merged into {into}. Cost ${cost:.2}."),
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
            ProjectHeldBody { spent, limit } => match lang {
                Ja => format!(
                    "使用額 ${spent:.2} / ${limit:.2}。予算を上げるまで、順番待ちの issue を止めています。"
                ),
                En => format!(
                    "Spent ${spent:.2} of ${limit:.2}. Queued issues are on hold until the budget is raised."
                ),
            },
            ReportQueue => match lang {
                Ja => "報告のキュー".into(),
                En => "report queue".into(),
            },
            ReportDecisions { n } => match lang {
                Ja => format!("報告のキューで判断 {n} 件が待っています。"),
                En => format!(
                    "{n} decision{} waiting in the report queue.",
                    if n == 1 { "" } else { "s" }
                ),
            },
            AnswerForm => match lang {
                Ja => "回答フォーム".into(),
                En => "answer form".into(),
            },
            FormQuestions { n } => match lang {
                Ja => format!("回答フォームで質問 {n} 件が待っています。"),
                En => format!(
                    "{n} question{} waiting in an answer form.",
                    if n == 1 { "" } else { "s" }
                ),
            },
            TrayShow => match lang {
                Ja => "my-harness を表示".into(),
                En => "Show my-harness".into(),
            },
            TrayQuit => match lang {
                Ja => "終了".into(),
                En => "Quit".into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Msg<'static>> {
        use Msg::*;
        let scopes = [
            BudgetScope::Daily,
            BudgetScope::Monthly,
            BudgetScope::ProjectId(3),
            BudgetScope::Project("web"),
        ];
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
            StillWaiting { id: 1, title: "t" },
            NeedsInputFor { minutes: 20 },
            DiscordCost,
            DiscordDuration,
            DiscordOpen,
            BotFinished { name: "Ann" },
            BotFinishedMeta {
                secs: 75,
                cost: 0.1,
            },
            IssueQuestion { id: 1, title: "t" },
            IssueReviewReady { id: 1, title: "t" },
            IssueReviewMeta {
                cost: 1.0,
                duration: "3m 4s",
                files: 2,
            },
            IssueFailed { id: 1, title: "t" },
            IssueFailedMeta {
                cost: 1.0,
                attempts: 3,
            },
            IssueMerged { id: 1, title: "t" },
            IssueMergedBody {
                branch: "b",
                into: "main",
                cost: 1.0,
            },
            RoutineTitle { bot: "Ann", id: 2 },
            RoutineCouldNotStart { error: "boom" },
            RoutineNoText,
            RoutineEndedEarly,
            RoutineStillRunning,
            BotFallbackName { id: 4 },
            ProjectHeldBody {
                spent: 1.0,
                limit: 2.0,
            },
            ReportQueue,
            ReportDecisions { n: 2 },
            AnswerForm,
            FormQuestions { n: 2 },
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
    fn durations_and_waits() {
        assert_eq!(duration(Lang::En, 3725), "1h 2m");
        assert_eq!(duration(Lang::Ja, 3725), "1時間2分");
        assert_eq!(duration(Lang::Ja, 64), "1分4秒");
        assert_eq!(duration(Lang::En, 5), "5s");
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
            std::sync::Arc::new(router::ScriptedLlm::new([])),
            std::sync::Arc::new(router::Catalog::from_models(vec![])),
        )
        .unwrap();
        assert_eq!(lang(&core), Lang::En);
        core.db.set_setting(LANG_KEY, &"ja").unwrap();
        assert_eq!(lang(&core), Lang::Ja);
        core.db.set_setting(LANG_KEY, &"system").unwrap();
        assert_eq!(lang(&core), system_lang());
    }
}
