PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value INTEGER NOT NULL) STRICT;
INSERT OR IGNORE INTO metadata (key, value) VALUES ('revision', 0);
CREATE TABLE IF NOT EXISTS invocations (
  id TEXT PRIMARY KEY, run_key TEXT NOT NULL, registration TEXT NOT NULL,
  registered_at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS invocations_run ON invocations(run_key);
CREATE TABLE IF NOT EXISTS streams (
  invocation_id TEXT NOT NULL REFERENCES invocations(id), id TEXT NOT NULL,
  last_sequence INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(invocation_id, id)
) STRICT;
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  invocation_id TEXT NOT NULL REFERENCES invocations(id), stream_id TEXT NOT NULL,
  sequence INTEGER NOT NULL, received_at INTEGER NOT NULL, event TEXT NOT NULL,
  UNIQUE(invocation_id, stream_id, sequence)
) STRICT;
CREATE INDEX IF NOT EXISTS events_invocation ON events(invocation_id, id);
CREATE INDEX IF NOT EXISTS events_summary ON events(invocation_id, id) WHERE json_extract(event, '$.kind') IN (
  'invocation_start', 'invocation_finish', 'heartbeat', 'plan_summary',
  'queued', 'dispatched', 'completed', 'blocked'
) OR json_array_length(event, '$.matrixJobs') > 0;
CREATE TABLE IF NOT EXISTS github (
  run_key TEXT PRIMARY KEY, snapshot TEXT NOT NULL, updated_at INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS runs (
  run_key TEXT PRIMARY KEY, repository_id TEXT, run_id TEXT NOT NULL,
  run_attempt INTEGER NOT NULL, metadata TEXT NOT NULL,
  registered_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS runs_identity ON runs(repository_id, run_id, run_attempt) WHERE repository_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS graph_blocks (
  id TEXT PRIMARY KEY, data BLOB, remote TEXT,
  CHECK(data IS NOT NULL OR remote IS NOT NULL)
) STRICT;
CREATE INDEX IF NOT EXISTS graph_pending ON graph_blocks(id) WHERE data IS NOT NULL;
CREATE TABLE IF NOT EXISTS artifact_timelines (
  id TEXT PRIMARY KEY, data BLOB NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS artifact_reports (
  run_key TEXT NOT NULL REFERENCES runs(run_key), artifact_id TEXT NOT NULL, reports TEXT NOT NULL,
  PRIMARY KEY(run_key, artifact_id)
) STRICT;
CREATE TABLE IF NOT EXISTS run_aliases (
  alias TEXT PRIMARY KEY, run_key TEXT NOT NULL REFERENCES runs(run_key)
) STRICT;
CREATE TABLE IF NOT EXISTS github_deliveries (
  id TEXT PRIMARY KEY, event TEXT NOT NULL, digest TEXT NOT NULL,
  run_key TEXT REFERENCES runs(run_key), received_at INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS derivation_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_key TEXT NOT NULL REFERENCES runs(run_key),
  invocation_id TEXT NOT NULL REFERENCES invocations(id),
  drv_path TEXT NOT NULL, total INTEGER NOT NULL, retained_from INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL, UNIQUE(invocation_id, drv_path)
) STRICT;
CREATE INDEX IF NOT EXISTS log_lookup ON derivation_logs(run_key, drv_path, updated_at DESC);
CREATE TABLE IF NOT EXISTS log_blocks (
  file INTEGER NOT NULL REFERENCES derivation_logs(id) ON DELETE CASCADE,
  start INTEGER NOT NULL, size INTEGER NOT NULL, digest TEXT NOT NULL,
  data BLOB, remote TEXT, modified INTEGER NOT NULL, PRIMARY KEY(file, start),
  CHECK(data IS NOT NULL OR remote IS NOT NULL)
) STRICT;
CREATE INDEX IF NOT EXISTS log_pending ON log_blocks(modified) WHERE data IS NOT NULL;
INSERT OR IGNORE INTO metadata VALUES ('log_pending_bytes', 0);
CREATE TRIGGER IF NOT EXISTS log_insert AFTER INSERT ON log_blocks BEGIN
  UPDATE metadata SET value = value + length(new.data) WHERE key = 'log_pending_bytes';
END;
CREATE TRIGGER IF NOT EXISTS log_deleted AFTER DELETE ON log_blocks WHEN old.data IS NOT NULL BEGIN
  UPDATE metadata SET value = value - length(old.data) WHERE key = 'log_pending_bytes';
END;
CREATE TRIGGER IF NOT EXISTS log_uploaded AFTER UPDATE OF data ON log_blocks WHEN new.data IS NULL BEGIN
  UPDATE metadata SET value = value - length(old.data) WHERE key = 'log_pending_bytes';
END;
