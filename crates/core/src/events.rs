//! Core -> UI event bus. src-tauri forwards every variant to the webview as `core-event`.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// `Stream` is by far the most frequent variant; boxing its event would allocate once per streamed delta.
#[allow(clippy::large_enum_variant)]
pub enum CoreEvent {
    /// Live model output for a thread.
    Stream {
        thread_id: i64,
        event: router::Event,
    },
    /// A row was appended to (or rewritten in) `events` for this thread.
    ThreadChanged {
        thread_id: i64,
    },
    BotStatus {
        bot_id: i64,
        status: String,
    },
    /// A task was created or its status/note/percent/activity changed.
    TaskChanged {
        task_id: i64,
        bot_id: i64,
        status: String,
    },
    /// A report queue entry (`reports.rs`) was queued, updated, taken, resolved or dismissed.
    ReportChanged {
        report_id: i64,
        bot_id: i64,
        status: String,
    },
    /// An answer form (`forms.rs`) was shown, answered or dismissed.
    FormChanged {
        form_id: i64,
        bot_id: i64,
        status: String,
    },
    /// Show as an OS notification (src-tauri suppresses it while the window is focused).
    Notification(Notification),
    /// Dock badge: items waiting on the user (queued reports, open answer forms).
    Badge {
        count: u32,
    },
    ForgetChanged {
        job_id: i64,
        state: String,
    },
    /// New subscription quota snapshots (usage poll or response headers) for this provider.
    QuotaChanged {
        provider: String,
    },
    /// A thread's turn waits for a usage limit to reset (`until`: when it sends the request again), or the
    /// wait ended (`None`). The row is in `limit_waits` (`limits.rs`).
    LimitWait {
        thread_id: i64,
        until: Option<i64>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    NeedsInput,
    BudgetExceeded,
    QuotaLow,
    /// A subscription window refuses requests until it resets.
    QuotaExhausted,
    RoutineResult,
    LongTaskDone,
    /// A repo's `target` directory outgrew `target_size_warn_gb`.
    DiskLow,
    /// A bot registered a project (`projects::register`).
    ProjectRegistered,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Notification {
    pub kind: NotificationKind,
    pub title: String,
    /// 1-3 lines: result summary, cost, duration, changed files.
    pub body: String,
    /// Deep link, e.g. `harness://task/12`.
    pub link: Option<String>,
    pub bot_id: Option<i64>,
}
