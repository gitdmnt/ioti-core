-- OWNER: CoreProjects (the ioti app's schema, app::SCHEMA). A project is a named place to work: a git repository, how its tasks are integrated, and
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
