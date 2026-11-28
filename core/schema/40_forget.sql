-- OWNER: Forget (the ioti app's schema, app::SCHEMA). plan holds content only until applied or discarded, then is wiped (set to '{}').
-- After verify, a failed job's plan holds only residual refs ({"residuals":[{kind,id,path}]}), never text.
-- target is wiped to '' once the job is done or discarded.
-- state: searching|ready|applying|verifying|done|failed|discarded
CREATE TABLE IF NOT EXISTS forget_jobs (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
  target TEXT NOT NULL,
  state TEXT NOT NULL,
  plan TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL,
  thread_id INTEGER REFERENCES threads(id) ON DELETE SET NULL -- the agent's thread while it runs; NULL after
);
-- Audit keeps counts only.
CREATE TABLE IF NOT EXISTS forget_audit (
  id INTEGER PRIMARY KEY,
  job_id INTEGER REFERENCES forget_jobs(id) ON DELETE SET NULL,
  ts INTEGER NOT NULL,
  bot_id INTEGER,
  deleted_memories INTEGER NOT NULL,
  deleted_events INTEGER NOT NULL,
  rewritten_events INTEGER NOT NULL,
  rewritten_other INTEGER NOT NULL,
  residual_hits INTEGER NOT NULL
);
