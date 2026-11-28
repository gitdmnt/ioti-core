-- OWNER: Skills (the ioti app's schema, app::SCHEMA): what tasks tell of the skills; they point at core's `skills`.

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
