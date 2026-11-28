-- OWNER: StatsNotify (the ioti app's schema, app::SCHEMA). One row per notification sent (notify.rs).
CREATE TABLE IF NOT EXISTS notification_log (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  kind TEXT NOT NULL,
  channel TEXT NOT NULL,              -- os|discord
  bot_id INTEGER,
  ok INTEGER NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 1,
  error TEXT,                         -- status/kind only, never message text
  dedupe_key TEXT                     -- once-per-period alerts (budget, quota, escalation)
);
CREATE INDEX IF NOT EXISTS idx_notification_log_ts ON notification_log(ts);
CREATE INDEX IF NOT EXISTS idx_notification_log_key ON notification_log(dedupe_key);
