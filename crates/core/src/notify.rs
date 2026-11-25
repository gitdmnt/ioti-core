//! OWNER: StatsNotify. Channels: OS notification + Dock badge (via CoreEvent, rendered by src-tauri) and Discord webhook.

use crate::{Core, Notification};

/// Routes by kind per settings, posts to Discord with retry, emits CoreEvent::Notification, logs delivery.
pub async fn send(core: &Core, n: Notification) -> anyhow::Result<()> {
    let _ = (core, n);
    todo!("StatsNotify")
}

/// Recomputes needs_input + review count and emits CoreEvent::Badge.
pub fn refresh_badge(core: &Core) -> anyhow::Result<()> {
    let _ = core;
    todo!("StatsNotify")
}
