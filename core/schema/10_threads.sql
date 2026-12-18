-- OWNER: CoreBots (core's schema, db::CORE; design-crate-split 6.1). Content-bearing tables (forget scope):
-- threads/events/events_fts, prefix_snapshots, memories/memories_fts.
-- A thread is a conversation or a work thread (a task's, a forget job's, a skill review's: the row using it points
-- at it). A conversation is the default one of a bot (`bots.thread_id`) or has a channel (`platform`, `address`,
-- `label`; design-thread-unification 3.3). `bot_id` (the bot it belongs to) is a column the ioti app adds (its
-- `Schema::added_columns`); core never reads it. Content-bearing column (forget scope): label.
CREATE TABLE IF NOT EXISTS threads (
  id INTEGER PRIMARY KEY,
  epoch INTEGER NOT NULL DEFAULT 0,   -- compaction epoch; frozen prefix is keyed by it
  platform TEXT,                      -- the channel's entrance (discord); NULL = no channel
  address TEXT,                       -- where on that entrance, unique per connection (`<connection>/<channel id>`); core never reads it
  label TEXT NOT NULL DEFAULT '',     -- the channel's name in the prefix (`#general`, `a direct message`)
  created_at INTEGER NOT NULL,
  CHECK ((platform IS NULL) = (address IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS threads_channel ON threads(platform, address) WHERE address IS NOT NULL;

-- The tools a scope allows by name (design-crate-split 5.4.1); U1 writes the `thread` scope only. No row: no limit.
-- `scope_id` references nothing: a thread's rows go with it (`thread::delete_tools`).
CREATE TABLE IF NOT EXISTS tool_lists (
  scope_kind TEXT NOT NULL,
  scope_id INTEGER NOT NULL,
  tools TEXT NOT NULL,                -- JSON array of names, sorted; '[]' = nothing allowed
  PRIMARY KEY (scope_kind, scope_id)
);

-- The scopes a thread's conversation belongs to (`thread::link_scope`): who may search it with conversation_search.
-- A thread has any number of scopes (a bot's, a project's, `all`). `scope_id` references nothing:
-- `scopes::forget` deletes a scope's rows; a thread's rows go with it.
CREATE TABLE IF NOT EXISTS thread_scopes (
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  scope_kind TEXT NOT NULL,
  scope_id INTEGER NOT NULL,
  PRIMARY KEY (scope_kind, scope_id, thread_id)
);

-- Append-only transcript. kind: 'message' (body = router::Message JSON) | 'summary' (body = {"text": ...}, starts an epoch)
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  epoch INTEGER NOT NULL,
  kind TEXT NOT NULL,
  body TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  origin TEXT, -- user-role messages: human | bot (orchestrator → task) | system (routines, reports); NULL = infer
  speaker_id INTEGER -- speakers.id of who wrote a user-role message; NULL = the owner (app, or the owner's DM)
);
CREATE INDEX IF NOT EXISTS idx_events_thread ON events(thread_id, id);
-- rowid = events.id; text = plain text extracted from body. Inserts are maintained by thread.rs (extraction needs Rust);
-- the delete trigger keeps FK cascades (thread/bot deletion) from leaving orphaned index rows.
-- Trigram (substring match: Japanese has no spaces between words) and keeps the text: query terms shorter than a
-- trigram are matched on it (memory::FullText). db.rs rebuilds an index made with another tokenizer.
CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(text, tokenize='trigram');
CREATE TRIGGER IF NOT EXISTS events_ad AFTER DELETE ON events BEGIN
  DELETE FROM events_fts WHERE rowid = old.id;
END;

-- Frozen system prefix per thread+epoch. blocks = JSON Vec<router::SystemBlock>; hashes = JSON {section: hash}
CREATE TABLE IF NOT EXISTS prefix_snapshots (
  thread_id INTEGER PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  epoch INTEGER NOT NULL,
  blocks TEXT NOT NULL,
  hashes TEXT NOT NULL,
  skills TEXT  -- JSON {name: description}: the skill list of `blocks`, then of each change told since (skills::notice)
);

-- visibility: pinned (full text in the prompt) | indexed (title + id in the prompt, body via search/get) | search (not in the prompt)
-- scope (`scopes::ScopeRef`, design-crate-split 5.3): the kind's name and one of its ids; it references nothing,
-- `scopes::forget` deletes a scope's rows when its owner goes
-- Memories are permanent; expires_at (explicit only) demotes to `search` when reached, it never deletes.
-- source: user|self|update|task|consolidation, optionally with a ref (`task:7`)
-- title: one line for the index ('' = derived from text); invalidate_note: free text for a later LLM check
-- stale: 1 = a `review` trigger fired (or the LLM judged invalidate_note true); the memory needs a review
-- invalidate_checked_at: last time an LLM judged invalidate_note (M10 P3, oldest first, rate limited)
CREATE TABLE IF NOT EXISTS memories (
  id INTEGER PRIMARY KEY,
  scope_kind TEXT NOT NULL,
  scope_id INTEGER NOT NULL,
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
CREATE INDEX IF NOT EXISTS memories_scope ON memories(scope_kind, scope_id, visibility);
-- Trigram like events_fts; short query terms are matched on the memories columns.
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(text, title, invalidate_note, content='memories', content_rowid='id', tokenize='trigram');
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
-- target_kind task: done|failed|ended (the app fires them); memory: changed|removed.
-- action expire: visibility = search; review: stale = 1. The trigger row is deleted when it fires.
CREATE TABLE IF NOT EXISTS memory_triggers (
  id INTEGER PRIMARY KEY,
  memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  target_kind TEXT NOT NULL,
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

-- A turn waiting for a subscription window to reset (limits.rs): it sends its request again at `until`.
CREATE TABLE IF NOT EXISTS limit_waits (
  thread_id INTEGER PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  window TEXT NOT NULL,
  resets_at INTEGER,
  until INTEGER NOT NULL,
  since INTEGER NOT NULL,
  error TEXT NOT NULL DEFAULT ''
);

-- A prompt queued to `thread_id` (5.5) on schedule (`routines.rs`). last_result: what the last run reported.
CREATE TABLE IF NOT EXISTS routines (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  cron TEXT NOT NULL,
  prompt TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  last_run_at INTEGER,
  last_result TEXT
);

-- A prompt queued once to `thread_id` at `run_at` (`schedules.rs`). fired_at: when it was queued to the
-- conversation; the row goes once the conversation has taken it (its system input is in `events`).
CREATE TABLE IF NOT EXISTS schedules (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  run_at INTEGER NOT NULL,
  prompt TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  fired_at INTEGER
);

-- Messages the user queued for a busy conversation (Ctrl/Cmd+Enter, `bots::queue_user_message`), oldest first; each
-- starts a turn of its own once the running one ends. Forget does not search it: a row lives only until that turn.
CREATE TABLE IF NOT EXISTS queued_inputs (
  id INTEGER PRIMARY KEY,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE, -- the conversation it waits for
  text TEXT NOT NULL,     -- as typed: shown while it waits, and put back in the box when taken back
  content TEXT NOT NULL,  -- JSON ioti_router::Content list the turn gets (a skill invocation expanded)
  created_at INTEGER NOT NULL
);
