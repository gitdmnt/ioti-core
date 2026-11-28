-- OWNER: Skills (core's schema, db::CORE). One row per skill directory found by discovery (`skills.rs`, design-skills 4.4). The body stays in
-- the file; rows hold where it is, what the list shows and the user's switches. A row outlives its directory:
-- discovery sets missing_at and moves the row (switches and reads included) when the same name and hash turn up
-- elsewhere (7.4). Skills are written as ordinary files; discovery checks a SKILL.md whose hash changed (`problem`).
CREATE TABLE IF NOT EXISTS skills (
  id INTEGER PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('repo','bot','shared','external','bundled')),
  scope_kind TEXT NOT NULL,              -- who sees it (`scopes::ScopeRef`): all, bot, project
  scope_id INTEGER NOT NULL,             -- the scope's id; 0 for all
  name TEXT NOT NULL,
  dir TEXT NOT NULL,                     -- absolute path of the skill directory as found (not canonicalised)
  description TEXT NOT NULL DEFAULT '',  -- sanitised, one line; when_to_use appended
  hash TEXT NOT NULL DEFAULT '',         -- sha256 of SKILL.md last seen
  priority INTEGER NOT NULL DEFAULT 0,   -- lower wins a name collision (4.2 order, then root order)
  hide INTEGER NOT NULL DEFAULT 0,       -- frontmatter hide / disable-model-invocation: readable, not listed
  problem TEXT,                          -- why the skill cannot load (no description, bad name, too large...); NULL = loads
  missing_at INTEGER,                    -- when discovery stopped finding the directory; NULL = present
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','stale','archived')),
  pinned INTEGER NOT NULL DEFAULT 0,
  disabled INTEGER NOT NULL DEFAULT 0,
  locked INTEGER NOT NULL DEFAULT 0,     -- never put away automatically (7.4); set only from the UI
  created_at INTEGER NOT NULL,
  created_by_kind TEXT,                  -- the work it came from (`task`, the app's); a label, no scope kind
  created_by_id INTEGER,
  updated_at INTEGER,                    -- when discovery last saw SKILL.md change in place
  patch_count INTEGER NOT NULL DEFAULT 0, -- how many times it did
  read_count INTEGER NOT NULL DEFAULT 0,
  last_read_at INTEGER,
  archived_at INTEGER,
  archive_reason TEXT CHECK (archive_reason IN ('unused','user','scope_removed')),
  origin_dir TEXT,                       -- archived: where the directory was (restored there); `dir` is where it is
  stash_dir TEXT,                        -- archived: where it was moved (`skills-stash/`)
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
