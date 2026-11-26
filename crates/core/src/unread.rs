//! OWNER: CoreBots. Unread bot replies: reply turns that ended while their conversation was not on screen.
//!
//! `bots.unread` counts them across restarts. What is on screen lives in memory: the UI reports the bot
//! whose conversation it shows (`set_open`), the shell whether the window is focused (`set_focused`). A bot is
//! on screen only when both hold; it is read as soon as it is.

use rusqlite::{OptionalExtension, params};

use crate::bots::Bot;
use crate::i18n::Msg;
use crate::{Core, CoreEvent, Notification, NotificationKind};

/// Lines and characters of the reply an OS notification shows.
const BODY_LINES: usize = 3;
const BODY_CHARS: usize = 200;

#[derive(Default)]
pub struct Screen {
    open: Option<i64>,
    focused: bool,
}

impl Screen {
    fn on_screen(&self) -> Option<i64> {
        self.open.filter(|_| self.focused)
    }
}

/// The UI shows this bot's conversation (`None`: some other view).
pub fn set_open(core: &Core, bot_id: Option<i64>) -> anyhow::Result<()> {
    let mut s = core.screen.lock().unwrap();
    s.open = bot_id;
    read_on_screen(core, &s)
}

/// The main window gained or lost focus.
pub fn set_focused(core: &Core, focused: bool) -> anyhow::Result<()> {
    let mut s = core.screen.lock().unwrap();
    s.focused = focused;
    read_on_screen(core, &s)
}

/// The caller holds the screen lock, so a reply ending meanwhile cannot mark the shown bot unread.
fn read_on_screen(core: &Core, s: &Screen) -> anyhow::Result<()> {
    match s.on_screen() {
        Some(id) => update(core, id, "0"),
        None => Ok(()),
    }
}

/// Sets `bots.unread` to the SQL expression `to`; emits the new count when it changed.
fn update(core: &Core, bot_id: i64, to: &str) -> anyhow::Result<()> {
    let unread: Option<u32> = core.db.with(|c| {
        Ok(c.query_row(
            &format!(
                "UPDATE bots SET unread = {to} WHERE id = ?1 AND unread != {to} RETURNING unread"
            ),
            params![bot_id],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    if let Some(unread) = unread {
        core.emit(CoreEvent::BotUnread { bot_id, unread });
        crate::notify::refresh_badge(core)?;
    }
    Ok(())
}

/// A reply turn of `bot` ended (`failed`: on an error). Off screen it counts as unread and, with `notify`
/// (no one else tells the user, as Discord or a routine result does), sends a notification.
pub(crate) async fn reply_ended(core: &Core, bot: &Bot, answer: &str, failed: bool, notify: bool) {
    {
        let s = core.screen.lock().unwrap();
        if s.on_screen() == Some(bot.id) {
            return;
        }
        if let Err(e) = update(core, bot.id, "unread + 1") {
            tracing::warn!("bot {} unread: {e:#}", bot.id);
        }
    }
    if !notify {
        return;
    }
    let mut body: String = answer
        .trim()
        .lines()
        .take(BODY_LINES)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(BODY_CHARS)
        .collect();
    if failed {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&Msg::BotStopped.text(crate::i18n::lang(core)));
    }
    let n = Notification {
        kind: NotificationKind::BotReply,
        title: bot.name.clone(),
        body,
        link: Some(format!("harness://bot/{}", bot.id)),
        bot_id: Some(bot.id),
    };
    if let Err(e) = crate::notify::send(core, n).await {
        tracing::warn!("bot {} reply notification: {e:#}", bot.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil;
    use crate::bots::{self, BotInput};

    fn unread(core: &Core, id: i64) -> u32 {
        bots::get(core, id).unwrap().unread
    }

    fn drain(events: &mut crate::events::Receiver) -> Vec<CoreEvent> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn off_screen_replies_are_unread_until_shown_in_a_focused_window() {
        let (core, _llm, _dir) = testutil::core(vec![], 200_000);
        let mk = |name: &str| {
            bots::create(
                &core,
                &BotInput {
                    name: name.into(),
                    model: "test/m".into(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let (ann, bob) = (mk("Ann"), mk("Bob"));
        let mut events = core.events.subscribe();

        // Ann's conversation is open but the window is not focused: unread, notified, counted.
        set_open(&core, Some(ann.id)).unwrap();
        reply_ended(&core, &ann, "line1\nline2\nline3\nline4", false, true).await;
        assert_eq!(unread(&core, ann.id), 1);
        let (mut notes, mut badge, mut marks) = (Vec::new(), None, Vec::new());
        for ev in drain(&mut events) {
            match ev {
                CoreEvent::Notification(n) => notes.push(n),
                CoreEvent::Badge { count } => badge = Some(count),
                CoreEvent::BotUnread { bot_id, unread } => marks.push((bot_id, unread)),
                _ => {}
            }
        }
        assert_eq!((marks, badge), (vec![(ann.id, 1)], Some(1)));
        let [n] = &notes[..] else { panic!("{notes:?}") };
        assert!(matches!(n.kind, NotificationKind::BotReply));
        assert_eq!(
            (n.title.as_str(), n.body.as_str()),
            ("Ann", "line1\nline2\nline3")
        );
        assert_eq!(n.link, Some(format!("harness://bot/{}", ann.id)));

        // A second reply counts too (its notification falls in the dedupe window).
        reply_ended(&core, &ann, "more", false, true).await;
        assert_eq!(unread(&core, ann.id), 2);

        // Focusing the window with Ann open reads her.
        set_focused(&core, true).unwrap();
        assert_eq!(unread(&core, ann.id), 0);
        assert!(drain(&mut events).iter().any(|ev| matches!(
            ev,
            CoreEvent::BotUnread { bot_id, unread: 0 } if *bot_id == ann.id
        )));

        // On screen a reply stays read and notifies nothing; another bot's reply is unread.
        reply_ended(&core, &ann, "again", false, true).await;
        reply_ended(&core, &bob, "", true, true).await;
        assert_eq!((unread(&core, ann.id), unread(&core, bob.id)), (0, 1));
        let notes: Vec<_> = drain(&mut events)
            .into_iter()
            .filter_map(|ev| match ev {
                CoreEvent::Notification(n) => Some(n),
                _ => None,
            })
            .collect();
        let [n] = &notes[..] else { panic!("{notes:?}") };
        assert_eq!(
            (n.bot_id, n.body.as_str()),
            (Some(bob.id), "Stopped on an error.")
        );

        // Opening Bob reads him; leaving the window makes the next reply unread again. A reply the user
        // got elsewhere (Discord) is unread here too, without a notification.
        set_open(&core, Some(bob.id)).unwrap();
        assert_eq!(unread(&core, bob.id), 0);
        set_focused(&core, false).unwrap();
        reply_ended(&core, &bob, "x", false, false).await;
        assert_eq!(unread(&core, bob.id), 1);
        assert!(
            !drain(&mut events)
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Notification(_)))
        );
    }
}
