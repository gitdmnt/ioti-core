-- OWNER: lead (core's schema, db::CORE). Key/value settings (JSON values): discord webhook, budgets, notification routing.
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
