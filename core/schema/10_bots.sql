-- OWNER: CoreBots (the ioti app's schema, app::SCHEMA; design-crate-split 6.1). Content-bearing tables (forget scope):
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
  effort TEXT,                        -- reasoning effort of the bot's own turns (off|minimal|low|medium|high|xhigh|max); NULL = no reasoning request
  model_roles TEXT,                   -- JSON role → {model, effort} (roles.rs); `default` is the sub-agents' role; NULL = before per-bot roles
  memory_consolidate_pending INTEGER NOT NULL DEFAULT 0, -- unused since S6 of design-crate-split (consolidate::due asks the budget)
  status TEXT NOT NULL DEFAULT 'idle', -- idle|thinking|working|waiting|blocked|limited
  unread INTEGER NOT NULL DEFAULT 0,  -- replies that ended while the conversation was not on screen (unread.rs)
  created_at INTEGER NOT NULL,
  thread_id INTEGER REFERENCES threads(id) -- the default conversation (design-thread-unification 2.1); set at creation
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
