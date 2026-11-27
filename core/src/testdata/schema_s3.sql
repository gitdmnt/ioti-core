-- The schema before S4 of design-crate-split (df61a7a, after U1 and S3): memories with bot_id, project_id and
-- speaker_id, skills with created_task, routines and queued inputs of a bot. Test data for the S4 migration (db.rs).
-- OWNER: lead. Key/value settings (JSON values): discord webhook, budgets, notification routing.
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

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

-- OWNER: CoreProjects. A project is a named place to work: a git repository, how its tasks are integrated, and
-- the hooks run around that. Content-bearing columns (forget scope): project_hooks.name, project_hooks.command.
CREATE TABLE IF NOT EXISTS projects (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  path TEXT NOT NULL UNIQUE,            -- canonical git toplevel
  default_branch TEXT NOT NULL,          -- detected at registration
  integrate TEXT NOT NULL DEFAULT 'local', -- default way to integrate a task: local (rebase + fast-forward) | pr
  remote TEXT,                           -- remote to push to; `origin` when it exists at registration
  github_repo TEXT,                      -- owner/name, detected from the remote URL
  carry TEXT NOT NULL DEFAULT '[]',      -- JSON array of relative paths cloned into a new worktree; [] = detect
  bot_id INTEGER REFERENCES bots(id) ON DELETE SET NULL, -- the bot that holds the project memory (registered it)
  archived_at INTEGER,                   -- hidden from lists and bot tools
  skills_repo_autofix INTEGER NOT NULL DEFAULT 1, -- the review may fix the repository's skills (design-skills 7.7)
  created_at INTEGER NOT NULL
);

-- Commands run around a task's worktree: post_create (after the worktree is made), pre_merge (before integrating;
-- a failure stops the integration), post_merge (after it).
CREATE TABLE IF NOT EXISTS project_hooks (
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  point TEXT NOT NULL CHECK (point IN ('post_create','pre_merge','post_merge')),
  name TEXT NOT NULL,                    -- short name (e.g. clippy), unique per project and point
  command TEXT NOT NULL,                 -- one line run with `bash -c`
  timeout_secs INTEGER NOT NULL DEFAULT 600,
  enabled INTEGER NOT NULL DEFAULT 1,
  position INTEGER NOT NULL DEFAULT 0,   -- order within a point
  created_at INTEGER NOT NULL,
  UNIQUE (project_id, point, name)
);

-- OWNER: StatsNotify. Numbers and ids only; never prompt/response text (keeps forget out of stats).
CREATE TABLE IF NOT EXISTS requests (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  thread_id INTEGER,
  epoch INTEGER,                      -- threads.epoch at request time
  thread_kind TEXT NOT NULL,          -- bot|task|forget|compaction|memory|image|skill
  bot_id INTEGER,
  project_id INTEGER,
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  api TEXT NOT NULL,
  stop_reason TEXT NOT NULL,
  error_kind TEXT,                    -- http_429|http_5xx|auth|network|aborted|other
  http_status INTEGER,
  retries INTEGER NOT NULL DEFAULT 0,
  duration_ms INTEGER NOT NULL,
  ttft_ms INTEGER,
  input_tokens INTEGER NOT NULL,
  output_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL,
  cache_write_tokens INTEGER NOT NULL,
  cost_input REAL NOT NULL,
  cost_output REAL NOT NULL,
  cost_cache_read REAL NOT NULL,
  cost_cache_write REAL NOT NULL,
  cost_total REAL NOT NULL,
  cost_no_cache REAL NOT NULL,        -- what the prompt would have cost with zero cache hits
  context_window INTEGER NOT NULL,
  sections TEXT NOT NULL DEFAULT '{}',-- JSON {system,tools,memory,history,tool_results: est. tokens}
  prefix_hashes TEXT NOT NULL DEFAULT '{}', -- JSON {section: hash}
  cache_break TEXT,                   -- first section whose hash differs from the previous request on this thread
  cache_miss_cost REAL NOT NULL DEFAULT 0 -- $ lost because tokens cached by the previous request on this thread were not read
);
CREATE INDEX IF NOT EXISTS idx_requests_ts ON requests(ts);
CREATE INDEX IF NOT EXISTS idx_requests_thread ON requests(thread_id, id);

CREATE TABLE IF NOT EXISTS tool_calls (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  request_id INTEGER REFERENCES requests(id) ON DELETE SET NULL,
  thread_id INTEGER,
  tool TEXT NOT NULL,
  duration_ms INTEGER NOT NULL,
  is_error INTEGER NOT NULL,
  error_kind TEXT,
  args_chars INTEGER NOT NULL,
  result_chars INTEGER NOT NULL,
  truncated INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_tool_calls_ts ON tool_calls(ts);
CREATE INDEX IF NOT EXISTS idx_tool_calls_thread ON tool_calls(thread_id);

CREATE TABLE IF NOT EXISTS quota_snapshots (
  ts INTEGER NOT NULL,
  provider TEXT NOT NULL,
  window TEXT NOT NULL,
  used_fraction REAL NOT NULL,
  resets_at INTEGER,
  -- 1 when the provider refuses requests in this window until resets_at.
  limited INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_quota_snapshots ON quota_snapshots(provider, window, ts);

-- Latest normalized rate-limit header value per provider/model/key (router::RequestMetrics.rate_limit).
-- Resets are unix ms.
CREATE TABLE IF NOT EXISTS rate_limit_snapshots (
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  key TEXT NOT NULL,                  -- e.g. requests-remaining, tokens-reset
  ts INTEGER NOT NULL,
  value INTEGER NOT NULL,
  PRIMARY KEY (provider, model, key)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS memory_ops (
  ts INTEGER NOT NULL,
  bot_id INTEGER,
  op TEXT NOT NULL,                   -- add|replace|remove|search_hit|search_miss|compaction
  layer TEXT,
  n INTEGER NOT NULL DEFAULT 1
);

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

-- OWNER: Forget. plan holds content only until applied or discarded, then is wiped (set to '{}').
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

-- OWNER: Skills. One row per skill directory found by discovery (`skills.rs`, design-skills 4.4). The body stays in
-- the file; rows hold where it is, what the list shows and the user's switches. A row outlives its directory:
-- discovery sets missing_at and moves the row (lock included) when the same name and hash turn up elsewhere (7.4).
-- Content-bearing column (forget scope, SK-F1): description of managed skills (made from conversations).
CREATE TABLE IF NOT EXISTS skills (
  id INTEGER PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('repo','bot','shared','external','managed')),
  scope_kind TEXT NOT NULL CHECK (scope_kind IN ('project','bot','all')),
  scope_id INTEGER,                      -- project or bot id; NULL for all
  name TEXT NOT NULL,
  dir TEXT NOT NULL,                     -- absolute path of the skill directory as found (not canonicalised)
  description TEXT NOT NULL DEFAULT '',  -- sanitised, one line; when_to_use appended
  hash TEXT NOT NULL DEFAULT '',         -- sha256 of SKILL.md last seen or written
  priority INTEGER NOT NULL DEFAULT 0,   -- lower wins a name collision (4.2 order, then root order)
  hide INTEGER NOT NULL DEFAULT 0,       -- frontmatter hide / disable-model-invocation: readable, not listed
  problem TEXT,                          -- why the skill cannot load (no description, bad name...); NULL = loads
  missing_at INTEGER,                    -- when discovery stopped finding the directory; NULL = present
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','stale','archived')),
  pinned INTEGER NOT NULL DEFAULT 0,
  disabled INTEGER NOT NULL DEFAULT 0,
  locked INTEGER NOT NULL DEFAULT 0,     -- no automatic write of any kind (7.4); set only from the UI
  created_at INTEGER NOT NULL,
  created_task INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
  updated_at INTEGER,
  patch_count INTEGER NOT NULL DEFAULT 0,
  read_count INTEGER NOT NULL DEFAULT 0,
  last_read_at INTEGER,
  merged_into INTEGER REFERENCES skills(id) ON DELETE SET NULL,
  archived_at INTEGER,
  archive_reason TEXT CHECK (archive_reason IN ('unused','merged','user','project_removed')),
  origin_dir TEXT,                       -- archived: where the directory was (restored there); `dir` is where it is
  stash_dir TEXT,                        -- archived: where it was moved (`skills-stash/` or `skills-managed/.archive/`)
  repo_hash TEXT,                        -- the project's copy of its repository's skill of this name (7.7): that skill's hash when copied; NULL = no copy
  UNIQUE (kind, dir)
);
CREATE INDEX IF NOT EXISTS skills_name ON skills(name);

-- One row per read through the `skill` tool (design-skills 4.4): numbers and ids only. `skills.read_count` and
-- `last_read_at` are the running totals of these.
CREATE TABLE IF NOT EXISTS skill_reads (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  thread_id INTEGER,
  bot_id INTEGER,
  is_file INTEGER NOT NULL DEFAULT 0     -- a supporting file was read, not SKILL.md
);
CREATE INDEX IF NOT EXISTS skill_reads_skill ON skill_reads(skill_id, ts);

-- History of changes to a skill (design-skills 4.4, 7.5 and 10.1): one row per write or move, so a user can see
-- and undo it. The settings screen's history is the only place automatic changes are told (K11).
-- Content-bearing column (forget scope, SK-F1): summary.
CREATE TABLE IF NOT EXISTS skill_events (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  name TEXT NOT NULL,                    -- the skill's name at that time (before the change, for `renamed`)
  action TEXT NOT NULL CHECK (action IN ('created','patched','merged','archived','restored','reverted','promoted',
    'purged','external_changed','renamed','stale')),
  actor TEXT NOT NULL CHECK (actor IN ('review','curator','user','bot')),
  task_id INTEGER REFERENCES tasks(id) ON DELETE SET NULL, -- the task the change came from
  group_id TEXT,                         -- changes undone together (one curator round, one rename)
  moved_from TEXT,                       -- the skill directory before this change moved it (renamed, archived)
  opened_at INTEGER,                     -- when the user first opened the line; NULL = not seen yet
  summary TEXT NOT NULL DEFAULT ''       -- one line
);
CREATE INDEX IF NOT EXISTS skill_events_skill ON skill_events(skill_id, id);

-- The file before a write, one row per file written. The old text sits in `<data>/skill-versions/<skill id>/<event
-- id>/<rel_path>` (outside the skill directory); a row without `stored_path` is a file that did not exist.
CREATE TABLE IF NOT EXISTS skill_versions (
  id INTEGER PRIMARY KEY,
  event_id INTEGER NOT NULL REFERENCES skill_events(id) ON DELETE CASCADE,
  skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  rel_path TEXT NOT NULL,                -- from the skill directory
  existed INTEGER NOT NULL,              -- the file was there before the write
  hash_before TEXT NOT NULL DEFAULT '',
  hash_after TEXT NOT NULL DEFAULT '',   -- '' = the write removed the file
  stored_path TEXT
);
CREATE INDEX IF NOT EXISTS skill_versions_event ON skill_versions(event_id);

-- What a task's report said of the skills it read (design-skills 6.3, `task_report`'s `skill_feedback`): one row
-- per skill named, written when the turn is judged (`skills::judge`). Names the task cannot see are dropped.
-- Content-bearing column (forget scope, SK-F1): note.
CREATE TABLE IF NOT EXISTS skill_feedback (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  task_id INTEGER REFERENCES tasks(id) ON DELETE SET NULL,
  verdict TEXT NOT NULL CHECK (verdict IN ('helped','partial','wrong','outdated')),
  note TEXT NOT NULL DEFAULT ''          -- one line
);
CREATE INDEX IF NOT EXISTS skill_feedback_skill ON skill_feedback(skill_id, ts);

-- One row per ended task turn (design-skills 6.2): what the difficulty judgement counts that no other table keeps
-- (how often a task ran, failed, or stumbled while integrating), and what the judgement said. Numbers only.
CREATE TABLE IF NOT EXISTS task_turns (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  status TEXT NOT NULL CHECK (status IN ('done','failed')),
  merge_trouble INTEGER NOT NULL DEFAULT 0, -- the integration hit a rebase conflict or a failed pre_merge hook
  tool_calls INTEGER NOT NULL DEFAULT 0, -- the task's tool calls so far (at the judgement when judged)
  hard TEXT,                             -- the signals that hit, comma-separated ('' = none); NULL = not judged
  review INTEGER                         -- 1 = the 6.3 conditions send the task to review; NULL = not judged
);
CREATE INDEX IF NOT EXISTS task_turns_task ON task_turns(task_id, id);

-- One row per skill review that got past the cost gate (design-skills 6.5): it ran, or waits for the one review
-- slot. A review the gate stopped leaves no row, so "once per task, again after 40 more tool calls" (6.2) counts
-- from the reviews that were really run. Numbers only.
CREATE TABLE IF NOT EXISTS skill_reviews (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  tool_calls INTEGER NOT NULL DEFAULT 0, -- the task's tool calls when it was sent to the review
  method TEXT NOT NULL CHECK (method IN ('fork','summary')),
  result TEXT CHECK (result IN ('done','failed')),  -- NULL = waiting or running
  thread_id INTEGER REFERENCES threads(id) ON DELETE SET NULL -- the review's thread (kept, emptied when it ends)
);
CREATE INDEX IF NOT EXISTS skill_reviews_task ON skill_reviews(task_id, id);

-- Names a skill had before (design-skills 7.8): a rename leaves the old name here, so `skill` still finds the skill
-- under it and no new skill takes it until the user removes the row. At most 10 per skill.
CREATE TABLE IF NOT EXISTS skill_aliases (
  id INTEGER PRIMARY KEY,
  skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  alias TEXT NOT NULL,
  scope_kind TEXT NOT NULL CHECK (scope_kind IN ('project','bot','all')),
  scope_id INTEGER,
  reason TEXT NOT NULL CHECK (reason IN ('renamed','merged')),
  created_at INTEGER NOT NULL,
  UNIQUE (skill_id, alias)
);
CREATE INDEX IF NOT EXISTS skill_aliases_alias ON skill_aliases(alias);

CREATE TABLE IF NOT EXISTS queued_inputs (
  id INTEGER PRIMARY KEY,
  bot_id INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
  text TEXT NOT NULL,     -- as typed: shown while it waits, and put back in the box when taken back
  content TEXT NOT NULL,  -- JSON ioti_router::Content list the turn gets (a skill invocation expanded)
  created_at INTEGER NOT NULL
);;
ALTER TABLE threads ADD COLUMN bot_id INTEGER REFERENCES bots(id) ON DELETE CASCADE;
