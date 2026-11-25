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
