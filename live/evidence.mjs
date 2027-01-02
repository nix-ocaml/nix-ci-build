import { createHash } from 'node:crypto';
import { zstdCompressSync, zstdDecompressSync } from 'node:zlib';
import { Worker } from 'node:worker_threads';
import { canonical } from './github.mjs';

// The event is the ordered, immutable fact. Large plan dictionaries are
// immutable too, but occur in live batches, the plan and the final report.
// Separate their identity from invocation timestamps and sequence numbers.
export function digest(data) {
  return createHash('sha256').update(data).digest('hex');
}

export function packEvent(event, blocks) {
  if (!event.derivations?.length) return event;
  const { derivations, ...header } = event;
  const data = JSON.stringify(canonical(derivations));
  if (data.length < 4096) return event;
  const id = digest(data);
  if (!blocks.has(id)) blocks.set(id, zstdCompressSync(data));
  return { ...header, derivationBlock: { id, count: derivations.length } };
}

export function saveBlocks(db, blocks) {
  if (!blocks.size) return;
  const put = db.prepare('INSERT OR IGNORE INTO graph_blocks (id, data) VALUES (?, ?)');
  for (const [id, data] of blocks) put.run(id, data);
}

// Keep lifecycle and matrix evidence immediately available to the run list.
// A complete live invocation takes precedence, so most requests never need
// to decode a worker's fallback timeline. The combined report can reuse it.
const lifecycle = new Set(['invocation_start', 'invocation_finish', 'heartbeat', 'plan_summary',
  'queued', 'dispatched', 'completed', 'blocked']);

export function packReports(reports, blocks = new Map()) {
  const timelines = new Map();
  const headers = reports.map(({ registration, events, planDigest }) => {
    const packed = events.map(event => packEvent(event, blocks));
    const summary = packed.filter((e, i) => lifecycle.has(e.kind) || e.matrixJobs?.length || i === packed.length - 1);
    if (summary.length === packed.length) return { registration, events: packed, planDigest };
    const data = JSON.stringify(canonical(packed));
    const timeline = digest(data);
    timelines.set(timeline, zstdCompressSync(data));
    return { registration, events: summary, timeline, planDigest };
  });
  return { blocks, timelines, headers: JSON.stringify(headers) };
}

export function saveEvidence(db, { blocks, timelines }) {
  saveBlocks(db, blocks);
  const put = db.prepare('INSERT OR IGNORE INTO artifact_timelines (id, data) VALUES (?, ?)');
  for (const [id, data] of timelines) put.run(id, data);
}

export function readTimeline(db, report) {
  if (!report.timeline) return report.events;
  const { data } = db.prepare('SELECT data FROM artifact_timelines WHERE id = ?').get(report.timeline);
  return JSON.parse(zstdDecompressSync(data).toString());
}

// GitHub archives can contain tens of MB of JSON. Inflate, validate,
// canonicalize and compress it off the HTTP and gRPC event loop.
export function prepareEvidence(workerData, signal) {
  return new Promise((resolve, reject) => {
    signal?.throwIfAborted();
    const worker = new Worker(new URL('./evidence-worker.mjs', import.meta.url), {
      workerData, execArgv: [],
      resourceLimits: { maxOldGenerationSizeMb: 256, maxYoungGenerationSizeMb: 16 },
    });
    // Let the worker stop its native subprocess before ending the thread.
    // A synchronous parser or legacy compaction still has a hard stop.
    let hardStop;
    const abort = () => {
      if (workerData.path) return void worker.terminate();
      worker.postMessage('abort');
      hardStop = setTimeout(() => { void worker.terminate(); }, 1000);
    };
    signal?.addEventListener('abort', abort, { once: true });
    let result, failure;
    worker.once('message', value => { result = value; });
    worker.once('error', error => { failure = error; });
    worker.once('exit', code => {
      clearTimeout(hardStop);
      signal?.removeEventListener('abort', abort);
      if (signal?.aborted) reject(signal.reason);
      else if (failure) reject(failure);
      else if (code || !result) reject(new Error('Evidence processing interrupted'));
      else resolve(result);
    });
  });
}

export async function compactLegacy(store, path, signal) {
  const db = store.db;
  if (!path || path === ':memory:' || db.prepare("SELECT 1 FROM metadata WHERE key='compact_evidence'").get()) return;
  if (db.prepare('SELECT 1 FROM events LIMIT 1').get() || db.prepare('SELECT 1 FROM artifact_reports LIMIT 1').get()) {
    await prepareEvidence({ path }, signal);
  } else {
    db.exec("INSERT INTO metadata VALUES ('compact_evidence', 1)");
  }
}
