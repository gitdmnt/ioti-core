-- OWNER: lead. Key/value settings (JSON values): discord webhook, budgets, notification routing.
CREATE TABLE IF NOT EXISTS settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
