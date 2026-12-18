//! OWNER: Core. Core -> UI event bus. src-tauri forwards every variant to the webview as `core-event`.
//!
//! Every subscriber gets every event in emit order on a queue of its own, and no event is dropped except
//! stream deltas (`TextDelta`, `ThinkingDelta`, `ToolCallDelta`): once `DELTA_BACKLOG` of them wait unread,
//! further deltas for that subscriber are dropped and it reads `RecvError::Lagged` where they were, so it can
//! re-read what they would have shown. Notifications, forms, reports, tasks, the badge, and the start and end
//! of each request are never lost however slow a subscriber is; they are rare, so the queue stays small.
//! (A `tokio::sync::broadcast` channel drops the oldest events of any kind once a subscriber falls behind.)

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
pub use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::mpsc;

/// Unread stream deltas a subscriber may have before further deltas are dropped for it.
pub const DELTA_BACKLOG: usize = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// `Stream` is by far the most frequent variant; boxing its event would allocate once per streamed delta.
#[allow(clippy::large_enum_variant)]
pub enum CoreEvent {
    /// Live model output for a thread.
    Stream {
        thread_id: i64,
        event: ioti_router::Event,
    },
    /// A tool is starting in this thread; cancelled and unknown calls do not emit this event.
    ToolStarted {
        thread_id: i64,
        name: String,
        arguments: serde_json::Value,
    },
    /// A row was appended to (or rewritten in) `events` for this thread.
    ThreadChanged {
        thread_id: i64,
    },
    BotStatus {
        bot_id: i64,
        status: String,
    },
    /// The status of a conversation's queue (`bots.rs`): idle|thinking|working|waiting|blocked|limited. The app turns
    /// it into `BotStatus` for a bot's default conversation and `ChannelStatus` for one with a channel (`app.rs`).
    ThreadStatus {
        thread_id: i64,
        status: String,
    },
    /// A conversation's turn ended after the model ran (not when it failed before, or ran no model).
    TurnEnded {
        thread_id: i64,
        /// The visible text of its last assistant message; empty when a channel's bot kept quiet.
        answer: String,
        failed: bool,
        /// Stopped (by the user, or by a message that interrupts).
        aborted: bool,
        /// The names of the tools it called, in order.
        tools_called: Vec<String>,
        /// Someone waited for the answer (`bots::enqueue` with a reply: a routine), and tells it itself.
        awaited: bool,
    },
    /// A routine's run ended (`routines::fire`): `text` is what it reports (`Routine::last_result`).
    RoutineEnded {
        routine_id: i64,
        /// Where the routine's prompt went.
        thread_id: i64,
        text: String,
        /// It never started, ended early or is still running; false when the turn answered.
        failed: bool,
    },
    /// A schedule (`schedules.rs`) was created, cancelled, fired or taken by its conversation; read the list again.
    ScheduleChanged {
        schedule_id: i64,
        /// Where its prompt goes.
        thread_id: i64,
    },
    /// The status of a conversation with a channel (`thread::Conversation`), the same values as `BotStatus`.
    /// Kept in memory only: `bots.status` is the default conversation's.
    ChannelStatus {
        thread_id: i64,
        bot_id: i64,
        status: String,
    },
    /// The messages queued for a bot (`bots::queued`) changed: one was queued, started its turn or was taken back.
    /// The ioti app's, from `ThreadQueueChanged` of the bot's default conversation (`app.rs`).
    QueueChanged {
        bot_id: i64,
    },
    /// The messages queued on a thread (`turns::queued`) changed.
    ThreadQueueChanged {
        thread_id: i64,
    },
    /// A bot's row changed outside the editor (its generated icon arrived); read it again.
    BotChanged {
        bot_id: i64,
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
    /// The count of a bot's unread replies changed (`unread.rs`); 0 = read.
    BotUnread {
        bot_id: i64,
        unread: u32,
    },
    /// Dock badge: items waiting on the user (queued reports, open answer forms, unread bot replies).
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
        /// The wait has just begun (not renewed, not one left by the last run).
        #[serde(default)]
        started: bool,
    },
    /// A bot's Discord connection (ioti-discord) changed state; read it with `ioti_discord::status`.
    DiscordChanged {
        bot_id: i64,
    },
    /// A host's own event, sent as its JSON as is (`{"type": "...", ...}`).
    #[serde(untagged)]
    Host(serde_json::Value),
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    #[default]
    NeedsInput,
    BudgetExceeded,
    QuotaLow,
    /// A subscription window refuses requests until it resets.
    QuotaExhausted,
    RoutineResult,
    /// A bot replied while its conversation was not on screen (`unread.rs`).
    BotReply,
    /// A repo's `target` directory outgrew `target_size_warn_gb`.
    DiskLow,
    /// A bot registered a project (`projects::register`).
    ProjectRegistered,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Notification {
    pub kind: NotificationKind,
    pub title: String,
    /// 1-3 lines: result summary, cost, duration, changed files.
    pub body: String,
    /// Deep link, e.g. `harness://task/12`.
    pub link: Option<String>,
    pub bot_id: Option<i64>,
}

impl CoreEvent {
    /// A stream delta: frequent, and only the live view of a request needs it (the message is stored at its end).
    fn is_delta(&self) -> bool {
        matches!(
            self,
            CoreEvent::Stream {
                event: ioti_router::Event::TextDelta { .. }
                    | ioti_router::Event::ThinkingDelta { .. }
                    | ioti_router::Event::ToolCallDelta { .. },
                ..
            }
        )
    }
}

// Nearly every item is an event; boxing it would allocate once per streamed delta.
#[allow(clippy::large_enum_variant)]
enum Item {
    Event(CoreEvent),
    /// Deltas were dropped here (the count is in `Backlog::dropped`).
    Lagged,
}

/// One subscriber's delta bookkeeping, shared by the bus and its `Receiver`.
#[derive(Default)]
struct Backlog {
    /// Deltas queued and not read yet.
    deltas: AtomicUsize,
    /// Deltas dropped since the subscriber last read `Lagged`.
    dropped: AtomicU64,
    /// A `Lagged` marker is queued and not read yet.
    marked: AtomicBool,
}

struct Sub {
    tx: mpsc::UnboundedSender<Item>,
    backlog: Arc<Backlog>,
}

/// See the module doc.
#[derive(Default)]
pub struct Bus {
    subs: Mutex<Vec<Sub>>,
}

impl Bus {
    pub fn subscribe(&self) -> Receiver {
        let (tx, rx) = mpsc::unbounded_channel();
        let backlog = Arc::new(Backlog::default());
        self.subs.lock().unwrap().push(Sub {
            tx,
            backlog: backlog.clone(),
        });
        Receiver { rx, backlog }
    }

    pub fn send(&self, event: CoreEvent) {
        let delta = event.is_delta();
        let mut subs = self.subs.lock().unwrap();
        // Subscribers whose `Receiver` was dropped go away here.
        subs.retain(|s| {
            let b = &s.backlog;
            let item = if !delta {
                Item::Event(event.clone())
            } else if b.deltas.load(Ordering::Acquire) < DELTA_BACKLOG {
                b.deltas.fetch_add(1, Ordering::AcqRel);
                Item::Event(event.clone())
            } else {
                b.dropped.fetch_add(1, Ordering::AcqRel);
                if b.marked.swap(true, Ordering::AcqRel) {
                    return !s.tx.is_closed();
                }
                Item::Lagged
            };
            s.tx.send(item).is_ok()
        });
    }
}

/// A subscriber's end of the bus; same results as a `broadcast::Receiver`.
pub struct Receiver {
    rx: mpsc::UnboundedReceiver<Item>,
    backlog: Arc<Backlog>,
}

impl Receiver {
    pub async fn recv(&mut self) -> Result<CoreEvent, RecvError> {
        match self.rx.recv().await {
            Some(item) => Ok(self.read(item)?),
            None => Err(RecvError::Closed),
        }
    }

    /// `recv` for a thread outside the async runtime.
    pub fn blocking_recv(&mut self) -> Result<CoreEvent, RecvError> {
        match self.rx.blocking_recv() {
            Some(item) => Ok(self.read(item)?),
            None => Err(RecvError::Closed),
        }
    }

    pub fn try_recv(&mut self) -> Result<CoreEvent, TryRecvError> {
        match self.rx.try_recv() {
            Ok(item) => self.read(item).map_err(|e| match e {
                RecvError::Lagged(n) => TryRecvError::Lagged(n),
                RecvError::Closed => TryRecvError::Closed,
            }),
            Err(mpsc::error::TryRecvError::Empty) => Err(TryRecvError::Empty),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(TryRecvError::Closed),
        }
    }

    fn read(&self, item: Item) -> Result<CoreEvent, RecvError> {
        let b = &self.backlog;
        match item {
            Item::Event(ev) => {
                if ev.is_delta() {
                    b.deltas.fetch_sub(1, Ordering::AcqRel);
                }
                Ok(ev)
            }
            Item::Lagged => {
                b.marked.store(false, Ordering::Release);
                Err(RecvError::Lagged(b.dropped.swap(0, Ordering::AcqRel)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(i: usize) -> CoreEvent {
        CoreEvent::Stream {
            thread_id: 1,
            event: ioti_router::Event::TextDelta {
                index: 0,
                delta: i.to_string(),
            },
        }
    }

    fn task(task_id: i64) -> CoreEvent {
        CoreEvent::TaskChanged {
            task_id,
            bot_id: 1,
            status: "running".into(),
        }
    }

    /// What `rx` has, as `d<delta>`, `t<task_id>` and `lagged <n>`.
    fn drain(rx: &mut Receiver) -> Vec<String> {
        let mut out = vec![];
        loop {
            out.push(match rx.try_recv() {
                Ok(CoreEvent::Stream {
                    event: ioti_router::Event::TextDelta { delta, .. },
                    ..
                }) => format!("d{delta}"),
                Ok(CoreEvent::TaskChanged { task_id, .. }) => format!("t{task_id}"),
                Ok(e) => panic!("unexpected {e:?}"),
                Err(TryRecvError::Lagged(n)) => format!("lagged {n}"),
                Err(TryRecvError::Empty) => return out,
                Err(TryRecvError::Closed) => panic!("closed"),
            });
        }
    }

    #[test]
    fn a_slow_subscriber_loses_only_deltas_past_the_backlog() {
        let bus = Bus::default();
        let mut slow = bus.subscribe();
        for i in 0..DELTA_BACKLOG {
            bus.send(delta(i));
        }
        bus.send(task(1));
        bus.send(delta(DELTA_BACKLOG));
        bus.send(task(2));
        bus.send(delta(DELTA_BACKLOG + 1));
        bus.send(task(3));

        let got = drain(&mut slow);
        assert_eq!(got.len(), DELTA_BACKLOG + 4);
        assert_eq!(got[0], "d0");
        assert_eq!(got[DELTA_BACKLOG..], ["t1", "lagged 2", "t2", "t3"]);

        // Caught up: deltas flow again, and a later lag is reported again.
        bus.send(delta(0));
        assert_eq!(drain(&mut slow), ["d0"]);
        for i in 0..=DELTA_BACKLOG {
            bus.send(delta(i));
        }
        assert_eq!(drain(&mut slow).last().unwrap(), "lagged 1");
    }

    #[test]
    fn each_subscriber_has_its_own_backlog_and_dropped_ones_go_away() {
        let bus = Bus::default();
        let mut slow = bus.subscribe();
        let mut fast = bus.subscribe();
        for i in 0..DELTA_BACKLOG + 5 {
            bus.send(delta(i));
            assert_eq!(drain(&mut fast), [format!("d{i}")]);
        }
        assert_eq!(drain(&mut slow).last().unwrap(), "lagged 5");

        drop(slow);
        bus.send(task(1));
        assert_eq!(bus.subs.lock().unwrap().len(), 1);
        assert_eq!(drain(&mut fast), ["t1"]);
    }

    #[tokio::test]
    async fn recv_ends_when_the_bus_is_gone() {
        let bus = Bus::default();
        let mut rx = bus.subscribe();
        bus.send(task(1));
        drop(bus);
        assert!(matches!(
            rx.recv().await,
            Ok(CoreEvent::TaskChanged { task_id: 1, .. })
        ));
        assert!(matches!(rx.recv().await, Err(RecvError::Closed)));
    }

    /// A host's event goes to the webview as the JSON of the variant it stands for, and reads back as `Host`.
    #[test]
    fn a_host_event_is_its_json_as_is() {
        let task = serde_json::to_value(task(7)).unwrap();
        let host = CoreEvent::Host(task.clone());
        assert_eq!(serde_json::to_value(&host).unwrap(), task);
        let other = serde_json::json!({"type": "app_only", "n": 1});
        let back: CoreEvent = serde_json::from_value(other.clone()).unwrap();
        assert!(matches!(back, CoreEvent::Host(v) if v == other));
        let back: CoreEvent = serde_json::from_value(task).unwrap();
        assert!(matches!(back, CoreEvent::TaskChanged { task_id: 7, .. }));
    }
}
