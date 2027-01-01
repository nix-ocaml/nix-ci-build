const MINUTE = 60_000;
const WINDOW = 3 * 24 * 60 * MINUTE;
const OVERLAP = 5 * MINUTE;
const MAX_ATTEMPTS = 5;

// GitHub sends delivery IDs as unquoted 64-bit integers. Use the JSON
// source digits because the Number passed to the reviver may be rounded.
function reviveDeliveryId(key, value, context) {
  return key === 'id' && typeof value === 'number' ? BigInt(context.source) : value;
}

function nextCursor(headers) {
  const next = headers.get('link')?.split(',').find(part => /;\s*rel="next"/.test(part));
  if (!next) return null;
  const cursor = new URL(next.match(/<([^>]+)>/)?.[1]).searchParams.get('cursor');
  if (!cursor) throw new Error('Invalid GitHub delivery cursor');
  return cursor;
}

// Keep only delivery identifiers and timestamps. Never persist responses,
// request headers or webhook payloads from the delivery history.
export class GithubSync {
  constructor(db, now = Date.now) {
    this.db = db;
    this.now = now;
    db.exec(`
      CREATE TABLE IF NOT EXISTS github_scans (
        scope TEXT PRIMARY KEY, succeeded INTEGER, failed INTEGER,
        started INTEGER, next_page INTEGER, discovered INTEGER NOT NULL DEFAULT 0
      ) STRICT;
      CREATE TABLE IF NOT EXISTS github_retries (
        guid TEXT PRIMARY KEY, delivery_id INTEGER NOT NULL, failed INTEGER NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL, recovered INTEGER
      ) STRICT;
    `);
  }

  progress(scope) {
    return this.db.prepare('SELECT * FROM github_scans WHERE scope=?').get(scope) || {};
  }

  success(scope, started) {
    this.db.prepare(`INSERT INTO github_scans(scope, succeeded) VALUES (?, ?)
      ON CONFLICT(scope) DO UPDATE SET succeeded=excluded.succeeded, failed=NULL, started=NULL, next_page=NULL`).run(scope, started);
  }

  failure(scope) {
    this.db.prepare(`INSERT INTO github_scans(scope, failed) VALUES (?, ?)
      ON CONFLICT(scope) DO UPDATE SET failed=excluded.failed`).run(scope, this.now());
  }

  advance(scope, started, nextPage, count) {
    this.db.prepare(`INSERT INTO github_scans(scope, started, next_page, discovered) VALUES (?, ?, ?, ?)
      ON CONFLICT(scope) DO UPDATE SET started=excluded.started, next_page=excluded.next_page,
        discovered=discovered+excluded.discovered`).run(scope, started, nextPage, count);
  }

  async deliveries(app, signal) {
    const started = this.now();
    const since = Math.max(started - WINDOW, (this.progress('deliveries').succeeded || 0) - OVERLAP);
    const seen = new Set();
    const successes = new Map();
    const failures = new Map();
    let cursor = null;
    do {
      if (seen.has(cursor) || seen.size >= 100) throw new Error('Incomplete GitHub delivery scan');
      seen.add(cursor);
      const path = '/app/hook/deliveries?per_page=100' + (cursor ? '&cursor=' + encodeURIComponent(cursor) : '');
      const page = await app.request(path, app.appJwt(), {
        signal, reviver: reviveDeliveryId, onHeaders: headers => { cursor = nextCursor(headers); },
      });
      if (!Array.isArray(page)) throw new Error('Invalid GitHub delivery history');
      for (const row of page) {
        const at = Date.parse(row.delivered_at);
        if (at < since) { cursor = null; continue; }
        const id = Number.isSafeInteger(row.id) ? BigInt(row.id) : row.id;
        if (!Number.isFinite(at) || !row.guid || typeof id !== 'bigint' || id < 1n || id > 0x7fffffffffffffffn)
          throw new Error('Invalid GitHub delivery');
        if (row.status === 'OK' || (row.status_code >= 200 && row.status_code < 300)) {
          successes.set(row.guid, at);
        } else if (row.status !== 'Pending' && !failures.has(row.guid)) {
          failures.set(row.guid, { id, at });
        }
      }
    } while (cursor);
    const remember = this.db.prepare(`INSERT OR IGNORE INTO github_retries(guid, delivery_id, failed, retry_at)
      VALUES (?, ?, ?, ?)`);
    const resolve = this.db.prepare('UPDATE github_retries SET recovered=? WHERE guid=? AND recovered IS NULL');
    for (const [guid, { id, at }] of failures) remember.run(guid, id, at, started);
    for (const [guid, at] of successes) resolve.run(at, guid);
    this.db.prepare('DELETE FROM github_retries WHERE failed < ?').run(started - WINDOW);
    this.success('deliveries', started);

    // An accepted POST only queues a delivery. Wait for a successful attempt
    // in the next history scan before reporting recovery.
    const due = this.db.prepare(`SELECT guid, CAST(delivery_id AS TEXT) AS delivery_id, attempts
      FROM github_retries WHERE recovered IS NULL AND attempts < ? AND retry_at <= ?
      ORDER BY retry_at LIMIT 10`).all(MAX_ATTEMPTS, started);
    let rejected = false;
    for (const row of due) {
      signal?.throwIfAborted();
      // Reserve before POST. A network timeout may mean GitHub accepted it.
      this.db.prepare('UPDATE github_retries SET attempts=attempts+1, retry_at=? WHERE guid=?')
        .run(this.now() + 2 ** (row.attempts + 1) * MINUTE, row.guid);
      try {
        await app.request(`/app/hook/deliveries/${row.delivery_id}/attempts`, app.appJwt(), { method: 'POST', signal });
      } catch (error) {
        if (signal?.aborted || [401, 403, 429].includes(error.githubStatus)) throw error;
        rejected = true;
      }
    }
    if (rejected) throw new Error('GitHub redelivery unavailable');
  }

  health(repositories) {
    const now = this.now();
    const scan = (scope, ttl) => {
      const row = this.progress(scope);
      return { lastSuccess: row.succeeded ?? null, lastFailure: row.failed ?? null,
        stale: !row.succeeded || now - row.succeeded > ttl, catchingUp: !!row.next_page, discovered: row.discovered || 0 };
    };
    const totals = this.db.prepare(`SELECT count(*) AS failed, count(recovered) AS recovered,
      count(*)-count(recovered) AS outstanding,
      count(*) FILTER (WHERE recovered IS NULL AND attempts>=? AND retry_at<=?) AS exhausted
      FROM github_retries WHERE failed >= ?`).get(MAX_ATTEMPTS, now, now - WINDOW);
    return {
      deliveries: { ...scan('deliveries', 5 * MINUTE), ...totals },
      installations: scan('installations', 15 * MINUTE),
      repositories: repositories.map(({ repository, repositoryId }) => ({
        repository, ...scan('repo:' + repositoryId, Math.max(5, repositories.length) * MINUTE),
      })),
    };
  }
}

export function startGithubMaintenance({ app, sync, onAccessChange, onWarning = console.warn }) {
  const controller = new AbortController();
  const { signal } = controller;
  let nextInventory = 0;
  let pending, timer;
  async function scan(scope, task) {
    try { await task(); }
    catch {
      if (signal.aborted) return;
      if (!sync.progress(scope).failed) onWarning('GitHub ' + scope + ' refresh failed. Retrying automatically.');
      sync.failure(scope);
    }
  }
  async function tick() {
    const started = sync.now();
    if (started >= nextInventory) {
      await scan('installations', async () => {
        if (await app.reconcileInstallations(signal)) onAccessChange();
        sync.success('installations', started);
        nextInventory = started + 5 * MINUTE;
      });
    }
    if (!signal.aborted) await scan('deliveries', () => sync.deliveries(app, signal));
  }
  function schedule() {
    pending = tick().catch(() => onWarning('GitHub maintenance failed. Retrying automatically.')).finally(() => {
      if (!signal.aborted) timer = setTimeout(schedule, MINUTE).unref();
    });
  }
  schedule();
  return async () => {
    controller.abort();
    clearTimeout(timer);
    await pending;
  };
}
