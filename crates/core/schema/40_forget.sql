-- OWNER: Forget. plan holds content only until applied or discarded, then is wiped (set to '{}').
-- state: searching|ready|applying|verifying|done|failed|discarded
CREATE TABLE IF NOT EXISTS forget_jobs (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
  target TEXT NOT NULL,
  state TEXT NOT NULL,
  plan TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL
);
-- Audit keeps counts only.
CREATE TABLE IF NOT EXISTS forget_audit (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  bot_id INTEGER,
  deleted_memories INTEGER NOT NULL,
  deleted_events INTEGER NOT NULL,
  rewritten_events INTEGER NOT NULL,
  rewritten_other INTEGER NOT NULL,
  residual_hits INTEGER NOT NULL
);
