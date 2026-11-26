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

-- History of writes to a skill (design-skills 4.4 and 7.5): one row per write, so a user can see and undo it.
-- Content-bearing column (forget scope, SK-F1): summary.
CREATE TABLE IF NOT EXISTS skill_events (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  skill_id INTEGER NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  name TEXT NOT NULL,                    -- the skill's name at that time
  action TEXT NOT NULL CHECK (action IN ('created','patched','promoted','reverted','external_changed')),
  actor TEXT NOT NULL CHECK (actor IN ('bot','user')),
  group_id TEXT,                         -- reserved for changes undone together (the curator)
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
