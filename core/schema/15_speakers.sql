-- OWNER: Discord. Stays in core's schema until S7 moves it, with the code reading it (thread.rs, channel.rs), to
-- ioti-discord (design-crate-split 5.7.2).
-- A person on a platform, one row across bots (design-multi-speaker 2.2). The owner typing in the app has no row.
-- Content-bearing column (forget scope): name.
CREATE TABLE IF NOT EXISTS speakers (
  id INTEGER PRIMARY KEY,
  platform TEXT NOT NULL,          -- discord
  external_id TEXT NOT NULL,       -- the platform's user id
  name TEXT NOT NULL DEFAULT '',   -- display name last seen
  created_at INTEGER NOT NULL,
  last_seen_at INTEGER NOT NULL,
  UNIQUE (platform, external_id)
);
