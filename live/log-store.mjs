import { createHash } from 'node:crypto';
import { LOG_BYTES, redactLog } from './logs.mjs';

const lifetime = 7 * 24 * 60 * 60 * 1000;

export function initializeLogs(db, now) {
  db.exec(`
    CREATE TABLE IF NOT EXISTS log_tails (
      id INTEGER PRIMARY KEY,
      run_key TEXT NOT NULL REFERENCES runs(run_key),
      invocation_id TEXT NOT NULL REFERENCES invocations(id),
      drv_path TEXT NOT NULL, text TEXT NOT NULL, truncated INTEGER NOT NULL,
      updated_at INTEGER NOT NULL,
      UNIQUE(invocation_id, drv_path)
    ) STRICT;
    CREATE INDEX IF NOT EXISTS logs_by_run ON log_tails(run_key, id);
    CREATE INDEX IF NOT EXISTS logs_by_age ON log_tails(updated_at);
  `);
  expireLogs(db, now);
}

export function expireLogs(db, now) {
  db.prepare('DELETE FROM log_tails WHERE updated_at <= ?').run(now - lifetime);
}

// Preserve exactly-once sequence checks after a tail is replaced or expired.
// Only the digest goes in the immutable event stream.
export function logReceipt(event) {
  return {
    kind: event.kind, sequence: event.sequence, occurredAtMs: event.occurredAtMs,
    digest: createHash('sha256').update(JSON.stringify(event)).digest('hex'),
  };
}

export function saveLog(db, invocation, event, now) {
  // Even an authenticated reporter is untrusted. Reapply redaction and
  // terminal control filtering independently at the storage boundary.
  const text = redactLog(event.logTail);
  if (!text || Buffer.byteLength(text) > LOG_BYTES) return;
  const { runKey, invocationId } = invocation;
  db.prepare(`INSERT OR REPLACE INTO log_tails
    (run_key, invocation_id, drv_path, text, truncated, updated_at) VALUES (?, ?, ?, ?, ?, ?)`)
    .run(runKey, invocationId, event.drvPath, text, Number(event.logTruncated), now);
  // Row IDs break ties for batches arriving at the same time. Keeping a
  // single replacement tail also bounds storage during a very noisy build.
  db.prepare(`DELETE FROM log_tails WHERE run_key = ? AND id <=
    (SELECT id FROM log_tails WHERE run_key = ? ORDER BY id DESC LIMIT 1 OFFSET 256)`).run(runKey, runKey);
  db.exec(`DELETE FROM log_tails WHERE id <=
    (SELECT id FROM log_tails ORDER BY id DESC LIMIT 1 OFFSET 4096)`);
}

export function readLog(db, runKey, drvPath, job, now) {
  const row = db.prepare(`SELECT t.text, t.truncated, t.updated_at AS updatedAt, t.invocation_id AS invocationId,
      json_extract(i.registration, '$.job.jobId') AS jobId
    FROM log_tails t JOIN invocations i ON i.id = t.invocation_id
    WHERE t.run_key = ? AND t.drv_path = ? AND t.updated_at > ?
      AND (? IS NULL OR t.invocation_id = ? OR json_extract(i.registration, '$.job.jobId') = ?)
    ORDER BY t.id DESC LIMIT 1`).get(runKey, drvPath, now - lifetime, job, job, job);
  return row ? { ...row, truncated: Boolean(row.truncated) } : null;
}
