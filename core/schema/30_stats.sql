-- OWNER: StatsNotify (core's schema, db::CORE: what the agent loop records). Numbers and ids only; never prompt/response text (keeps forget out of stats).
CREATE TABLE IF NOT EXISTS requests (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  thread_id INTEGER,
  epoch INTEGER,                      -- threads.epoch at request time
  thread_kind TEXT NOT NULL,          -- bot|channel|task|forget|compaction|memory|image|skill
  scope_kind TEXT,                    -- what the request worked for (`agent::Attribution::scope`); NULL = the thread's
  scope_id INTEGER,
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
  cache_miss_cost REAL NOT NULL DEFAULT 0, -- $ lost because tokens cached by the previous request on this thread were not read
  cost_known INTEGER NOT NULL DEFAULT 0 -- bit mask: input, output, cache read, cache write, total, no-cache, miss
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
  truncated INTEGER NOT NULL DEFAULT 0,
  peak_rss_bytes INTEGER              -- processes the call started (bash on the host, descendants included); NULL = none measured
);
CREATE INDEX IF NOT EXISTS idx_tool_calls_ts ON tool_calls(ts);
CREATE INDEX IF NOT EXISTS idx_tool_calls_thread ON tool_calls(thread_id);

-- The app process's resident memory, taken every `stats::SAMPLE_INTERVAL` (`stats::record_process_sample`).
CREATE TABLE IF NOT EXISTS process_samples (
  id INTEGER PRIMARY KEY,
  ts INTEGER NOT NULL,
  rss_bytes INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_process_samples_ts ON process_samples(ts);

-- The agent loops (`agent::run`) running at a process sample, one row each.
CREATE TABLE IF NOT EXISTS agent_samples (
  sample_id INTEGER NOT NULL REFERENCES process_samples(id) ON DELETE CASCADE,
  thread_id INTEGER NOT NULL,
  history_bytes INTEGER NOT NULL,     -- the loop's message history in memory (`stats::history_bytes`)
  PRIMARY KEY (sample_id, thread_id)
) WITHOUT ROWID;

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
