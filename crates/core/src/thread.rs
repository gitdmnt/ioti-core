//! OWNER: CoreBots. Threads and their append-only event log (+ events_fts).

use router::Message;

use crate::Core;

/// kind: bot|worker|forget|review
pub fn create(core: &Core, kind: &str, bot_id: Option<i64>, issue_id: Option<i64>) -> anyhow::Result<i64> {
    let _ = (core, kind, bot_id, issue_id);
    todo!("CoreBots")
}

/// Appends a message at the thread's current epoch, indexes its text in events_fts, emits ThreadChanged.
pub fn append_message(core: &Core, thread_id: i64, msg: &Message) -> anyhow::Result<i64> {
    let _ = (core, thread_id, msg);
    todo!("CoreBots")
}

/// The latest summary (if any) and the messages after it: what the next request replays.
pub fn load_live(core: &Core, thread_id: i64) -> anyhow::Result<(Option<String>, Vec<Message>)> {
    let _ = (core, thread_id);
    todo!("CoreBots")
}

/// Plain text used for events_fts (text, thinking, tool args, tool results).
pub fn plain_text(msg: &Message) -> String {
    let _ = msg;
    todo!("CoreBots")
}
