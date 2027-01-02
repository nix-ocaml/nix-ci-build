import { parentPort, workerData } from 'node:worker_threads';
import * as sqlite from 'node:sqlite';
import { importReport } from './artifacts.mjs';
import { canonical } from './github.mjs';
import { packEvent, packReports, saveBlocks, saveEvidence } from './evidence.mjs';

// Only compact immutable rows. Prepare data outside the write transaction,
// then commit each set of references and its contents together. This can
// safely restart or race with a retry on the collector's connection.
function compact(path) {
  const Database = sqlite.Database || sqlite.DatabaseSync;
  const db = new Database(path, { timeout: 5000 });
  try {
    db.exec('PRAGMA synchronous = FULL');
    const read = db.prepare('SELECT id, event FROM events WHERE id > ? AND length(CAST(event AS BLOB)) >= 4096 ORDER BY id LIMIT 8');
    const update = db.prepare('UPDATE events SET event = ? WHERE id = ?');
    let cursor = 0;
    for (;;) {
      const batch = read.all(cursor);
      if (!batch.length) break;
      const blocks = new Map();
      const packed = [];
      for (const row of batch) {
        cursor = row.id;
        const original = JSON.parse(row.event);
        const event = packEvent(original, blocks);
        if (event !== original) packed.push([JSON.stringify(canonical(event)), row.id]);
      }
      if (!packed.length) continue;
      db.exec('BEGIN IMMEDIATE');
      saveBlocks(db, blocks);
      for (const pair of packed) update.run(...pair);
      db.exec('COMMIT');
    }
    const archive = db.prepare('SELECT rowid, reports FROM artifact_reports WHERE rowid > ? ORDER BY rowid LIMIT 1');
    const replace = db.prepare('UPDATE artifact_reports SET reports = ? WHERE rowid = ?');
    cursor = 0;
    for (;;) {
      const row = archive.get(cursor);
      if (!row) break;
      cursor = row.rowid;
      const records = JSON.parse(row.reports);
      if (records.some(r => r.timeline)) continue;
      const prepared = packReports(records);
      db.exec('BEGIN IMMEDIATE');
      saveEvidence(db, prepared);
      replace.run(prepared.headers, row.rowid);
      db.exec('COMMIT');
    }
    db.prepare("INSERT OR REPLACE INTO metadata VALUES ('compact_evidence', 1)").run();
  } finally { db.close(); }
}

if (workerData.path) {
  compact(workerData.path);
  parentPort.postMessage(true);
} else {
  const { archive, run, jobs, options } = workerData;
  const controller = new AbortController();
  const abort = () => controller.abort();
  parentPort.once('message', abort);
  try {
    const { reports, blocks } = await importReport(archive, run, jobs, { ...options, signal: controller.signal });
    parentPort.postMessage(packReports(reports, blocks));
  } finally {
    parentPort.off('message', abort);
  }
}
