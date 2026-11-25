-- OWNER: CoreBots. Content-bearing tables (forget scope): threads/events/events_fts, prefix_snapshots, memories/memories_fts,
-- tasks (title, note), reports (title), report_sections (body), report_items (question, context, options, recommended,
-- default_value, answer, answer_note).
CREATE TABLE IF NOT EXISTS bots (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  avatar TEXT NOT NULL DEFAULT '',
  role_prompt TEXT NOT NULL DEFAULT '',
  model TEXT NOT NULL,                -- provider/id
  tools TEXT NOT NULL DEFAULT '[]',   -- JSON coding tool names; [] = all of tools::names()
  tools_tasks_only INTEGER NOT NULL DEFAULT 0, -- 1 = `tools` apply to sub-agent tasks only, not the bot's own thread
  model_roles TEXT,                   -- JSON role → {model, effort} (roles.rs); `default` has no model (= `model`); NULL = before per-bot roles
  memory_consolidate_pending INTEGER NOT NULL DEFAULT 0, -- 1 = pinned memory passed 80% of its budget (M10 P2 consolidates)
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
  role TEXT,                            -- model role named at creation (roles.rs); NULL = before roles
  effort TEXT,                          -- low|medium|high; NULL = no reasoning request
  status TEXT NOT NULL DEFAULT 'queued', -- queued|thinking|working|done|failed|cancelled
  note TEXT NOT NULL DEFAULT '',        -- latest progress note from the sub-agent (task_progress)
  percent INTEGER,                      -- 0-100 when the sub-agent reports one
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  finished_at INTEGER,
  started_at INTEGER                    -- first thinking/working; NULL = never ran or before this column (calendar.rs falls back)
);
CREATE INDEX IF NOT EXISTS idx_tasks_bot ON tasks(bot_id, id);

-- Reports to the user (`report_to_user`, reports.rs), one per topic: Markdown sections appended by the bot or its
-- sub-agent tasks, plus decision items answered in one form. Each section and item records the thread that wrote it;
-- on submit every answer goes back to the thread that asked (a finished task reopens).
-- Content-bearing columns (forget scope): reports.title, report_sections.body, report_items (question, context,
-- options, recommended, default_value, answer, answer_note).
CREATE TABLE IF NOT EXISTS reports (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','answered','dismissed')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,          -- last append
  answered_at INTEGER                   -- answered (submitted, or read when it has no items) or dismissed
);
CREATE INDEX IF NOT EXISTS idx_reports_bot ON reports(bot_id, status, id);

CREATE TABLE IF NOT EXISTS report_sections (
  id INTEGER PRIMARY KEY,
  report_id INTEGER NOT NULL REFERENCES reports(id) ON DELETE CASCADE,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE, -- the writing thread (bot or task)
  task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,              -- set when a sub-agent wrote it
  body TEXT NOT NULL DEFAULT '',        -- Markdown
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_report_sections ON report_sections(report_id, id);
CREATE INDEX IF NOT EXISTS idx_report_sections_task ON report_sections(task_id);

-- kind: choice | multi_choice | text | yes_no. answer: the option / text; multi_choice = JSON array; NULL = no option.
-- answer_note: the user's free text beside the options (option kinds); alone it is an "other" answer.
CREATE TABLE IF NOT EXISTS report_items (
  id INTEGER PRIMARY KEY,
  report_id INTEGER NOT NULL REFERENCES reports(id) ON DELETE CASCADE,
  section_id INTEGER NOT NULL REFERENCES report_sections(id) ON DELETE CASCADE,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE, -- the asking thread; gets the answer
  task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
  key TEXT NOT NULL,                    -- the asker's item id, unique per report
  question TEXT NOT NULL,
  context TEXT NOT NULL DEFAULT '',
  kind TEXT NOT NULL CHECK (kind IN ('choice','multi_choice','text','yes_no')),
  options TEXT NOT NULL DEFAULT '[]',   -- JSON array
  recommended TEXT,
  default_value TEXT,
  required INTEGER NOT NULL DEFAULT 1,
  answer TEXT,
  answer_note TEXT,
  answered_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_report_items ON report_items(report_id, id);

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

-- visibility: pinned (full text in the prompt) | indexed (title + id in the prompt, body via search/get) | search (not in the prompt)
-- scope: bot memories have bot_id; project memories have project_id
-- Memories are permanent; expires_at (explicit only) demotes to `search` when reached, it never deletes.
-- source: user|self|update|worker|task|consolidation, optionally with a ref (`task:7`, `worker:issue:3`)
-- title: one line for the index ('' = derived from text); invalidate_note: free text for a later LLM check
-- stale: 1 = a `review` trigger fired (or the LLM judged invalidate_note true); the memory needs a review
-- invalidate_checked_at: last time an LLM judged invalidate_note (M10 P3, oldest first, rate limited)
CREATE TABLE IF NOT EXISTS memories (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE,
  project_id INTEGER REFERENCES projects(id) ON DELETE CASCADE,
  visibility TEXT NOT NULL CHECK (visibility IN ('pinned','indexed','search')),
  title TEXT NOT NULL DEFAULT '',
  text TEXT NOT NULL,
  source TEXT NOT NULL DEFAULT 'self',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  expires_at INTEGER,
  last_used_at INTEGER,
  hit_count INTEGER NOT NULL DEFAULT 0,
  invalidate_note TEXT NOT NULL DEFAULT '',
  stale INTEGER NOT NULL DEFAULT 0,
  invalidate_checked_at INTEGER
);
CREATE INDEX IF NOT EXISTS memories_bot ON memories(bot_id, visibility);
CREATE INDEX IF NOT EXISTS memories_project ON memories(project_id, visibility);
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(text, title, invalidate_note, content='memories', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
  INSERT INTO memories_fts(rowid, text, title, invalidate_note) VALUES (new.id, new.text, new.title, new.invalidate_note);
END;
CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, text, title, invalidate_note) VALUES ('delete', old.id, old.text, old.title, old.invalidate_note);
END;
CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE OF text, title, invalidate_note ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, text, title, invalidate_note) VALUES ('delete', old.id, old.text, old.title, old.invalidate_note);
  INSERT INTO memories_fts(rowid, text, title, invalidate_note) VALUES (new.id, new.text, new.title, new.invalidate_note);
END;

-- Machine-checked invalidation: when (target_kind, target_id) emits `event`, apply `action` to the memory once.
-- target_kind task: done|failed|ended; issue: closed|merged|done; memory: changed|removed.
-- action expire: visibility = search; review: stale = 1. The trigger row is deleted when it fires.
CREATE TABLE IF NOT EXISTS memory_triggers (
  id INTEGER PRIMARY KEY,
  memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  target_kind TEXT NOT NULL CHECK (target_kind IN ('task','issue','memory')),
  target_id INTEGER NOT NULL,
  event TEXT NOT NULL,
  action TEXT NOT NULL CHECK (action IN ('expire','review'))
);
CREATE INDEX IF NOT EXISTS memory_triggers_target ON memory_triggers(target_kind, target_id, event);
CREATE INDEX IF NOT EXISTS memory_triggers_memory ON memory_triggers(memory_id);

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
