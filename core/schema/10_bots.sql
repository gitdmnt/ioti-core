-- OWNER: CoreBots. Content-bearing tables (forget scope): threads/events/events_fts, prefix_snapshots, memories/memories_fts,
-- tasks (title, note), task_reports (body, raw, note), user_forms (title, questions, answers).
CREATE TABLE IF NOT EXISTS bots (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  avatar TEXT NOT NULL DEFAULT '',
  avatar_subject TEXT NOT NULL DEFAULT '', -- creature of the generated icon (bot_icon.rs); '' = never drawn
  role_prompt TEXT NOT NULL DEFAULT '',
  model TEXT NOT NULL,                -- provider/id
  tools TEXT NOT NULL DEFAULT '[]',   -- JSON coding tool names; [] = all of tools::names()
  tools_tasks_only INTEGER NOT NULL DEFAULT 0, -- 1 = `tools` apply to sub-agent tasks only, not the bot's own thread
  model_roles TEXT,                   -- JSON role → {model, effort} (roles.rs); `default` has no model (= `model`); NULL = before per-bot roles
  memory_consolidate_pending INTEGER NOT NULL DEFAULT 0, -- 1 = pinned memory passed 80% of its budget (M10 P2 consolidates)
  status TEXT NOT NULL DEFAULT 'idle', -- idle|thinking|working|waiting|blocked|limited
  unread INTEGER NOT NULL DEFAULT 0,  -- replies that ended while the conversation was not on screen (unread.rs)
  created_at INTEGER NOT NULL,
  thread_id INTEGER REFERENCES threads(id) -- the default conversation (design-thread-unification 2.1); set at creation
);

-- A thread is a conversation or a work thread (a task's, a forget job's, a skill review's: the row using it points
-- at it). A conversation is the default one of a bot (`bots.thread_id`) or has a channel (`platform`, `address`,
-- `label`; design-thread-unification 3.3). `bot_id` (the bot it belongs to) is a column the host adds (db.rs
-- ADDED_COLUMNS). Content-bearing column (forget scope): label.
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

-- Sub-agent tasks delegated by a bot (the orchestrator). The instruction is the first user message of the task
-- thread and the result its last assistant message. Content-bearing columns (forget scope): title, note.
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL, -- where the task works; NULL = bot workspace
  title TEXT NOT NULL,
  model TEXT NOT NULL,                  -- provider/id
  role TEXT,                            -- model role named at creation (roles.rs); NULL = before roles
  effort TEXT,                          -- low|medium|high; NULL = no reasoning request
  status TEXT NOT NULL DEFAULT 'queued', -- waiting|queued|thinking|working|done|failed|cancelled
  note TEXT NOT NULL DEFAULT '',        -- latest progress note from the sub-agent (task_progress)
  percent INTEGER,                      -- 0-100 when the sub-agent reports one
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  finished_at INTEGER,
  started_at INTEGER,                   -- first thinking/working; NULL = never ran or before this column (calendar.rs falls back)
  isolation TEXT NOT NULL DEFAULT 'worktree', -- worktree | none (reads the project checkout as it is)
  worktree TEXT,                        -- absolute path of the task's worktree; NULL = not made yet or cleaned up
  branch TEXT,                          -- harness/task-<id>; stays after cleanup while it has commits not integrated
  base_sha TEXT,                        -- base commit of the last rebase (the next one is `rebase --onto <tip> <base_sha>`)
  base_ref TEXT,                        -- branch to rebase onto; NULL = the project default (local: default branch, pr: <remote>/<default>)
  -- none (nothing to integrate) | pending | merged | held | conflict | hook_failed | blocked | pr_open | stacked | pr_closed
  merge_state TEXT NOT NULL DEFAULT 'none',
  merged_sha TEXT,                      -- tip of the default branch after the last integration
  integrate TEXT,                       -- local | pr for this task only; NULL = the project's
  pr_number INTEGER,
  pr_url TEXT,
  github_issue INTEGER,                 -- GitHub issue number linked to the task
  hold INTEGER NOT NULL DEFAULT 0,      -- 1 = does not start until `task_start`
  scope TEXT                            -- JSON scope.rs Scope (globs the branch may change or delete); NULL = from before scopes, not checked
);
CREATE INDEX IF NOT EXISTS idx_tasks_bot ON tasks(bot_id, id);

-- `task_id` starts after `depends_on` is done and integrated. Set at creation only, so there are no cycles.
CREATE TABLE IF NOT EXISTS task_deps (
  task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  depends_on INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  PRIMARY KEY (task_id, depends_on)
);

-- The report queue (reports.rs): reports of sub-agent tasks that carry decisions for the user, each shown as a report
-- card with its answer form in the bot's main thread. kind: report (end of a turn, `task_report`) | ask (while
-- working, `ask`). status: queued (open) | resolved | dismissed; 'taken' is from before report cards and no longer used.
-- body: JSON {explanation, outcome, commits, files, checks, risks, decisions[{id, question, options, recommended, reason}],
-- learned, skill_feedback[{name, verdict, note}]} (the last two from `task_report` only, design-skills 6.3).
-- task_id NULL: migrated from a report the bot itself wrote (M12).
-- Content-bearing columns (forget scope): body, raw, note.
CREATE TABLE IF NOT EXISTS task_reports (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
  kind TEXT NOT NULL DEFAULT 'report' CHECK (kind IN ('report','ask')),
  status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','taken','resolved','dismissed')),
  body TEXT NOT NULL DEFAULT '{}',
  raw TEXT NOT NULL DEFAULT '',         -- the task's final message of that turn, verbatim
  note TEXT NOT NULL DEFAULT '',        -- what was decided (the answers), or why it closed
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  taken_at INTEGER,                     -- unused since report cards
  closed_at INTEGER,                    -- resolved or dismissed
  card_event INTEGER                    -- the report card's harness note in the bot's thread (events.id)
);
CREATE INDEX IF NOT EXISTS idx_task_reports_bot ON task_reports(bot_id, status, id);
CREATE INDEX IF NOT EXISTS idx_task_reports_task ON task_reports(task_id, status);

-- Answer forms (forms.rs): a report's decisions (entry_id) or a bot's quick form of `ask_user` (entry_id NULL).
-- open → answered | dismissed.
-- Content-bearing columns (forget scope): title, questions, answers.
CREATE TABLE IF NOT EXISTS user_forms (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  entry_id INTEGER REFERENCES task_reports(id) ON DELETE SET NULL, -- the queue entry the questions come from
  task_id INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','answered','dismissed')),
  title TEXT NOT NULL DEFAULT '',
  questions TEXT NOT NULL DEFAULT '[]', -- JSON [{id, question, options, recommended, reason, multi}]
  answers TEXT NOT NULL DEFAULT '[]',   -- JSON [{id, selected, other}]
  created_at INTEGER NOT NULL,
  closed_at INTEGER,                    -- answered or dismissed
  answered_via TEXT                     -- answered: discord (the bot recorded the user's Discord reply); NULL = in the app
);
CREATE INDEX IF NOT EXISTS idx_user_forms_bot ON user_forms(bot_id, status, id);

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
-- scope (memory::Scope): project memories have project_id; every other has bot_id, and a memory a bot keeps about a
-- speaker also speaker_id (design-multi-speaker 4.2); bot_id alone is the bot's global memory
-- Memories are permanent; expires_at (explicit only) demotes to `search` when reached, it never deletes.
-- source: user|self|update|task|consolidation, optionally with a ref (`task:7`)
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
  invalidate_checked_at INTEGER,
  speaker_id INTEGER REFERENCES speakers(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS memories_bot ON memories(bot_id, visibility);
CREATE INDEX IF NOT EXISTS memories_project ON memories(project_id, visibility);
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
-- target_kind task: done|failed|ended; memory: changed|removed. ponytail: databases made before M16 keep 'issue' in the CHECK (no row uses it).
-- action expire: visibility = search; review: stale = 1. The trigger row is deleted when it fires.
CREATE TABLE IF NOT EXISTS memory_triggers (
  id INTEGER PRIMARY KEY,
  memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  target_kind TEXT NOT NULL CHECK (target_kind IN ('task','memory')),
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

CREATE TABLE IF NOT EXISTS routines (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  cron TEXT NOT NULL,
  prompt TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  last_run_at INTEGER
);
