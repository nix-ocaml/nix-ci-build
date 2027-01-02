import { zstdCompressSync, zstdDecompressSync } from 'node:zlib';
import { digest } from './evidence.mjs';

const blockSize = 256 * 1024;
// Keep the local queue bounded on the single Fly volume, even during an
// object-store outage. Verified remote blocks do not count toward this limit.
const maxPending = 128 * 1024 * 1024;

export function initializeLogs(db) {
  db.exec(`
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
  `);
}

// The immutable event stream only needs enough evidence to reject a
// conflicting replay, even after a file rotates or its contents move.
export function logReceipt({ logChunk, ...event }) {
  return { ...event, digest: digest(logChunk) };
}

function decode(row, data) {
  const bytes = zstdDecompressSync(data, { maxOutputLength: blockSize });
  if (bytes.length !== row.size || digest(bytes) !== row.digest) throw new Error('Invalid log block');
  return bytes;
}

// Called inside the event batch transaction. A retry is already deduplicated
// by the stream sequence. An explicit offset zero means the file was replaced.
export function saveLog(db, invocation, event, now) {
  const { runKey, invocationId } = invocation;
  const { drvPath, logOffset, logChunk } = event;
  if (!logOffset) {
    db.prepare('DELETE FROM derivation_logs WHERE invocation_id = ? AND drv_path = ?').run(invocationId, drvPath);
    if (!logChunk.length) return true;
    db.prepare(`INSERT INTO derivation_logs(run_key, invocation_id, drv_path, total, updated_at)
      VALUES (?, ?, ?, 0, ?)`).run(runKey, invocationId, drvPath, now);
  }
  const file = db.prepare(`UPDATE derivation_logs SET total = total + ?, updated_at = ?
    WHERE invocation_id = ? AND drv_path = ? AND total = ? RETURNING id`)
    .get(logChunk.length, now, invocationId, drvPath, logOffset);
  if (!file) return false;
  let start = logOffset, bytes = logChunk;
  // Coalesce small live updates before archiving them. Already uploaded
  // blocks remain immutable, regardless of how often the builder flushes.
  const last = logOffset && db.prepare(`SELECT * FROM log_blocks WHERE file = ?
    ORDER BY start DESC LIMIT 1`).get(file.id);
  if (last?.data && last.size + bytes.length <= blockSize) {
    start = last.start;
    bytes = Buffer.concat([decode(last, last.data), bytes]);
    db.prepare('DELETE FROM log_blocks WHERE file = ? AND start = ?').run(file.id, start);
  }
  db.prepare(`INSERT INTO log_blocks(file, start, size, digest, data, modified) VALUES (?, ?, ?, ?, ?, ?)`)
    .run(file.id, start, bytes.length, digest(bytes), zstdCompressSync(bytes), now);
  return true;
}

export function trimLogs(db, limit = maxPending) {
  const usage = db.prepare("SELECT value FROM metadata WHERE key = 'log_pending_bytes'");
  if (usage.get().value <= limit) return;
  const oldest = db.prepare(`SELECT file, start + size AS end FROM log_blocks WHERE data IS NOT NULL ORDER BY modified, rowid LIMIT 1`);
  // Trim a little extra so an overloaded collector can keep up with writes.
  while (usage.get().value > limit * 0.9) {
    const row = oldest.get();
    if (!row) break;
    db.prepare('DELETE FROM log_blocks WHERE file = ? AND start < ?').run(row.file, row.end);
    db.prepare('UPDATE derivation_logs SET retained_from = ? WHERE id = ?').run(row.end, row.file);
  }
}

export async function offloadLogBlock(db, remote, signal, now = Date.now()) {
  const row = db.prepare(`SELECT * FROM log_blocks WHERE data IS NOT NULL
    AND (modified <= ? OR size = ?) ORDER BY modified LIMIT 1`).get(now - 30000, blockSize);
  if (!row) return false;
  await remote.put(row.digest, row.data, signal);
  decode(row, await remote.get(row.digest, signal));
  signal.throwIfAborted();
  // A local tail may have grown while the remote write was in progress.
  db.prepare(`UPDATE log_blocks SET data = NULL, remote = ?
    WHERE file = ? AND start = ? AND digest = ? AND data IS NOT NULL`)
    .run(remote.namespace, row.file, row.start, row.digest);
  return true;
}

export function lookupLog(db, runKey, drvPath, job) {
  const row = db.prepare(`SELECT l.id, l.total, l.retained_from AS retainedFrom, l.updated_at AS updatedAt,
      l.invocation_id AS invocationId, json_extract(i.registration, '$.job.jobId') AS jobId
    FROM derivation_logs l JOIN invocations i ON i.id = l.invocation_id
    WHERE l.run_key = ? AND l.drv_path = ?
      AND (? IS NULL OR l.invocation_id = ? OR json_extract(i.registration, '$.job.jobId') = ?)
    ORDER BY (l.invocation_id = ?) DESC, l.updated_at DESC, l.id DESC LIMIT 1`).get(runKey, drvPath, job, job, job, job);
  return row ? { ...row, truncated: row.retainedFrom > 0 } : null;
}

export async function* logBytes(db, remote, signal, file, start = file.retainedFrom, end = file.total) {
  const block = db.prepare('SELECT * FROM log_blocks WHERE file = ? AND start <= ? ORDER BY start DESC LIMIT 1');
  while (start < end) {
    signal.throwIfAborted();
    const row = block.get(file.id, start);
    if (!row || row.start + row.size <= start || (!row.data && (!remote || remote.namespace !== row.remote)))
      throw new Error('Missing log block');
    const data = row.data ?? await remote.get(row.digest, signal);
    const bytes = decode(row, data);
    yield bytes.subarray(start - row.start, Math.min(row.size, end - row.start));
    start = row.start + row.size;
  }
}

export async function logPage(db, remote, signal, file, { before, after }) {
  const forward = after != null && after <= file.total;
  let end = forward ? Math.min(file.total, Math.max(file.retainedFrom, after) + blockSize)
    : Math.max(file.retainedFrom, Math.min(file.total, before ?? file.total));
  const start = forward ? Math.max(file.retainedFrom, after) : Math.max(file.retainedFrom, end - blockSize);
  // A multi-byte character can straddle a block. Move only the open end
  // of a page so successive reads cover the original bytes exactly once.
  const chunks = [];
  const readEnd = forward && end < file.total ? end + 1 : end;
  for await (const bytes of logBytes(db, remote, signal, file, start, readEnd)) chunks.push(bytes);
  const data = Buffer.concat(chunks);
  const continuation = i => (data[i] & 0xc0) === 0x80;
  let skip = 0;
  if (forward) {
    const min = Math.max(start + 1, end - 3);
    while (end > min && continuation(end - start)) end--;
  } else if (start > file.retainedFrom) {
    while (skip < Math.min(3, end - start - 1) && continuation(skip)) skip++;
  }
  // A live write can end partway through a character. Keep the cursor
  // before it so the next poll can decode the entire character.
  if (end === file.total && data.length > skip) {
    let i = data.length - 1;
    while (i > skip && i > data.length - 4 && continuation(i)) i--;
    const lead = data[i];
    const width = lead < 0xc2 || lead > 0xf4 ? 1 : lead < 0xe0 ? 2 : lead < 0xf0 ? 3 : 4;
    if (data.length - i < width) end = start + i;
  }
  return { ...file, start: start + skip, end, text: data.toString('utf8', skip, end - start) };
}
