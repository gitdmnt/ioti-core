-- OWNER: CoreBots. Content-bearing tables (forget scope): threads/events/events_fts, prefix_snapshots, memories/memories_fts.
CREATE TABLE IF NOT EXISTS bots (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  avatar TEXT NOT NULL DEFAULT '',
  role_prompt TEXT NOT NULL DEFAULT '',
  model TEXT NOT NULL,                -- provider/id
  tools TEXT NOT NULL DEFAULT '[]',   -- JSON coding tool names; [] = all of tools::names()
  tools_tasks_only INTEGER NOT NULL DEFAULT 0, -- 1 = `tools` apply to sub-agent tasks only, not the bot's own thread
  status TEXT NOT NULL DEFAULT 'idle', -- idle|thinking|working|waiting|blocked|done
  created_at INTEGER NOT NULL
);

-- kind: 'bot' (the bot's eternal thread, one per bot), 'task' (one per sub-agent task, bot_id = owner),
-- 'worker' (one per issue attempt), 'forget', 'review'
CREATE TABLE IF NOT EXISTS threads (
  id INTEGER PRIMARY KEY,
  kind TEXT NOT NULL,
  bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
  issue_id INTEGER REFERENCES issues(id) ON DELETE CASCADE,
  epoch INTEGER NOT NULL DEFAULT 0,   -- compaction epoch; frozen prefix is keyed by it
  created_at INTEGER NOT NULL
);

-- Sub-agent tasks delegated by a bot (the orchestrator). The instruction is the first user message of the task
-- thread and the result its last assistant message. Content-bearing columns (forget scope): title, note.
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL, -- cwd = project repo; NULL = bot workspace
  title TEXT NOT NULL,
  model TEXT NOT NULL,                  -- provider/id
  status TEXT NOT NULL DEFAULT 'queued', -- queued|thinking|working|done|failed|cancelled
  note TEXT NOT NULL DEFAULT '',        -- latest progress note from the sub-agent (task_progress)
  percent INTEGER,                      -- 0-100 when the sub-agent reports one
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_tasks_bot ON tasks(bot_id, id);

-- Append-only transcript. kind: 'message' (body = router::Message JSON) | 'summary' (body = {"text": ...}, starts an epoch)
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  epoch INTEGER NOT NULL,
  kind TEXT NOT NULL,
  body TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  origin TEXT -- user-role messages: human | bot (orchestrator → task) | system (routines, reports, workers); NULL = infer
);
CREATE INDEX IF NOT EXISTS idx_events_thread ON events(thread_id, id);
-- rowid = events.id; text = plain text extracted from body. Inserts are maintained by thread.rs (extraction needs Rust);
-- the delete trigger keeps FK cascades (thread/bot deletion) from leaving orphaned index rows.
CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(text, content='', contentless_delete=1);
CREATE TRIGGER IF NOT EXISTS events_ad AFTER DELETE ON events BEGIN
  DELETE FROM events_fts WHERE rowid = old.id;
END;

-- Frozen system prefix per thread+epoch. blocks = JSON Vec<router::SystemBlock>; hashes = JSON {section: hash}
CREATE TABLE IF NOT EXISTS prefix_snapshots (
  thread_id INTEGER PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  epoch INTEGER NOT NULL,
  blocks TEXT NOT NULL,
  hashes TEXT NOT NULL
);

-- layer: profile (always in prompt) | log (dated events) | note (short-term, expires) | archive (search only)
-- scope: bot memories have bot_id; project memories have project_id
CREATE TABLE IF NOT EXISTS memories (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
  project_id INTEGER REFERENCES projects(id) ON DELETE CASCADE,
  layer TEXT NOT NULL CHECK (layer IN ('profile','log','note','archive')),
  text TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  expires_at INTEGER
);
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(text, content='memories', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
  INSERT INTO memories_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, text) VALUES ('delete', old.id, old.text);
  INSERT INTO memories_fts(rowid, text) VALUES (new.id, new.text);
END;

-- Durable turn journal: lets a turn resume after a crash.
CREATE TABLE IF NOT EXISTS journal (
  thread_id INTEGER PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  state TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS routines (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  cron TEXT NOT NULL,
  prompt TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  last_run_at INTEGER
);
