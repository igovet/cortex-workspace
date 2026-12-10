-- Versioned additive format-12 group; installed only by writable Initialize.
-- Local routing history: one immutable-in-practice outcome row per routed
-- coordinator segment or worker/review assignment, and decayed aggregates that
-- outlive the task's own rows.
CREATE TABLE IF NOT EXISTS routing_outcomes (
 id TEXT PRIMARY KEY NOT NULL,
 task_id TEXT NOT NULL REFERENCES tasks(id),
 scope TEXT NOT NULL CHECK(scope IN ('coordinator','worker','review')),
 task_type TEXT NOT NULL, tier TEXT, complexity TEXT,
 engine TEXT NOT NULL, model TEXT NOT NULL, effort TEXT NOT NULL,
 source TEXT NOT NULL,
 outcome TEXT NOT NULL CHECK(outcome IN ('completed','failed','cancelled','escalated_away')),
 first_pass INTEGER CHECK(first_pass IN (0,1)),
 rework_count INTEGER NOT NULL DEFAULT 0 CHECK(rework_count>=0),
 review_failures INTEGER NOT NULL DEFAULT 0 CHECK(review_failures>=0),
 verification_failures INTEGER NOT NULL DEFAULT 0 CHECK(verification_failures>=0),
 escalations INTEGER NOT NULL DEFAULT 0 CHECK(escalations>=0),
 duration_ms INTEGER CHECK(duration_ms IS NULL OR duration_ms>=0),
 prompts INTEGER CHECK(prompts IS NULL OR prompts>=0),
 tokens_total INTEGER CHECK(tokens_total IS NULL OR tokens_total>=0),
 recorded_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routing_outcomes_by_task ON routing_outcomes(task_id);
CREATE INDEX IF NOT EXISTS routing_outcomes_cell ON routing_outcomes(scope,task_type,engine,model,effort,recorded_at);
CREATE TABLE IF NOT EXISTS routing_cells (
 scope TEXT NOT NULL, task_type TEXT NOT NULL, engine TEXT NOT NULL, model TEXT NOT NULL, effort TEXT NOT NULL,
 weight REAL NOT NULL CHECK(weight>=0), ok REAL NOT NULL CHECK(ok>=0),
 rework REAL NOT NULL CHECK(rework>=0), review_fail REAL NOT NULL CHECK(review_fail>=0),
 token_sum REAL NOT NULL CHECK(token_sum>=0), token_weight REAL NOT NULL CHECK(token_weight>=0),
 duration_sum REAL NOT NULL CHECK(duration_sum>=0), duration_weight REAL NOT NULL CHECK(duration_weight>=0),
 last_at TEXT NOT NULL,
 PRIMARY KEY(scope,task_type,engine,model,effort)
) WITHOUT ROWID;
