-- The schema before M16 (commit 4c8c0be: issues, workers, the scheduler), for the migration test in db.rs.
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

-- The report queue (reports.rs): reports of sub-agent tasks that carry decisions for the user, taken one at a time by
-- the bot's main thread. kind: report (end of a turn, `task_report`) | ask (while working, `ask`).
-- body: JSON {outcome, commits, files, checks, risks, decisions[{id, question, options, recommended, reason}]}.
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
  note TEXT NOT NULL DEFAULT '',        -- the bot's note on resolve
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,          -- last replace or merge while queued
  taken_at INTEGER,
  closed_at INTEGER                     -- resolved or dismissed
);
CREATE INDEX IF NOT EXISTS idx_task_reports_bot ON task_reports(bot_id, status, id);
CREATE INDEX IF NOT EXISTS idx_task_reports_task ON task_reports(task_id, status);

-- Answer forms (forms.rs): decisions a bot puts to the user with `ask_user`. open → answered | dismissed.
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
  closed_at INTEGER                     -- answered or dismissed
);
CREATE INDEX IF NOT EXISTS idx_user_forms_bot ON user_forms(bot_id, status, id);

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
-- OWNER: CoreIssues. Content-bearing (forget scope): issues.title/body/acceptance, issue_comments.body.
CREATE TABLE IF NOT EXISTS projects (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  path TEXT NOT NULL,                 -- local git repo
  default_branch TEXT NOT NULL DEFAULT 'main',
  test_cmd TEXT,
  lint_cmd TEXT,
  bot_id INTEGER REFERENCES bots(id) ON DELETE SET NULL, -- lead bot
  worker_model TEXT,                  -- provider/id; NULL = lead bot's model
  budget_usd REAL,                    -- NULL = unlimited
  concurrency INTEGER NOT NULL DEFAULT 1,
  github_repo TEXT,                   -- owner/name for issue sync
  github_label TEXT,
  budget_hold INTEGER NOT NULL DEFAULT 0, -- 1 once BudgetExceeded was sent; cleared when back under budget
  created_at INTEGER NOT NULL
);

-- state: open|queued|running|needs_input|review|done|failed|cancelled
CREATE TABLE IF NOT EXISTS issues (
  id INTEGER PRIMARY KEY,
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  body TEXT NOT NULL DEFAULT '',
  acceptance TEXT NOT NULL DEFAULT '',
  priority INTEGER NOT NULL DEFAULT 0, -- higher first
  labels TEXT NOT NULL DEFAULT '[]',
  state TEXT NOT NULL DEFAULT 'open',
  attempts INTEGER NOT NULL DEFAULT 0,
  max_attempts INTEGER NOT NULL DEFAULT 3,
  branch TEXT,
  worktree TEXT,
  pr_url TEXT,
  github_number INTEGER,
  cost_usd REAL NOT NULL DEFAULT 0,
  model TEXT,                          -- provider/id used by the current attempt
  resume_thread INTEGER,               -- parked worker thread (needs_input/review) the next run continues
  created_at INTEGER NOT NULL,
  started_at INTEGER,
  finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_issues_project_state ON issues(project_id, state);

CREATE TABLE IF NOT EXISTS issue_deps (
  issue_id INTEGER NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
  depends_on INTEGER NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
  PRIMARY KEY (issue_id, depends_on)
);

-- author: user|agent|github
CREATE TABLE IF NOT EXISTS issue_comments (
  id INTEGER PRIMARY KEY,
  issue_id INTEGER NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
  author TEXT NOT NULL,
  body TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
-- OWNER: StatsNotify. Numbers and ids only; never prompt/response text (keeps forget out of stats).
CREATE TABLE IF NOT EXISTS requests (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  thread_id INTEGER,
  epoch INTEGER,                      -- threads.epoch at request time
  thread_kind TEXT NOT NULL,          -- bot|worker|forget|review|compaction|memory
  bot_id INTEGER,
  project_id INTEGER,
  issue_id INTEGER,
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
CREATE INDEX IF NOT EXISTS idx_requests_issue ON requests(issue_id);
CREATE INDEX IF NOT EXISTS idx_requests_thread ON requests(thread_id, id);

CREATE TABLE IF NOT EXISTS tool_calls (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  request_id INTEGER REFERENCES requests(id) ON DELETE SET NULL,
  thread_id INTEGER,
  issue_id INTEGER,
  tool TEXT NOT NULL,
  duration_ms INTEGER NOT NULL,
  is_error INTEGER NOT NULL,
  error_kind TEXT,
  args_chars INTEGER NOT NULL,
  result_chars INTEGER NOT NULL,
  truncated INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_tool_calls_ts ON tool_calls(ts);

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
  issue_id INTEGER,
  bot_id INTEGER,
  ok INTEGER NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 1,
  error TEXT,                         -- status/kind only, never message text
  dedupe_key TEXT                     -- once-per-period alerts (budget, quota, escalation)
);
CREATE INDEX IF NOT EXISTS idx_notification_log_ts ON notification_log(ts);
CREATE INDEX IF NOT EXISTS idx_notification_log_key ON notification_log(dedupe_key);

-- Every issue state change (CoreIssues calls stats::record_issue_transition).
CREATE TABLE IF NOT EXISTS issue_transitions (
  ts INTEGER NOT NULL,
  issue_id INTEGER NOT NULL,
  project_id INTEGER NOT NULL,
  from_state TEXT,
  to_state TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_issue_transitions_issue ON issue_transitions(issue_id, ts);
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
  created_at INTEGER NOT NULL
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
