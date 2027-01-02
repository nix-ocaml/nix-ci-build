import { once } from 'node:events';
import { HttpError, json } from './service.mjs';
import { logBytes, logPage, lookupLog } from './log-store.mjs';

function offset(query, name) {
  if (!query.has(name)) return;
  const raw = query.get(name);
  if (!/^\d+$/.test(raw) || !Number.isSafeInteger(Number(raw))) throw new HttpError(400, 'Invalid log offset');
  return Number(raw);
}

export async function serveLog(db, remote, signal, run, query, response, verify) {
  const before = offset(query, 'before'), after = offset(query, 'after');
  if (before != null && after != null) throw new HttpError(400, 'Choose a single log direction');
  const file = lookupLog(db, run.id, query.get('log'), query.get('job'));
  const download = query.get('download') === '1';
  if (!file) {
    if (download) throw new HttpError(404, 'Log not found');
    return json(response, 200, { log: null });
  }
  const controller = new AbortController();
  response.once('close', () => controller.abort());
  const active = AbortSignal.any([signal, controller.signal]);
  try {
    if (!download) {
      const log = await logPage(db, remote, active, file, { before, after });
      // An object fetch can race a logout, removal or permission refresh.
      await verify();
      return json(response, 200, { log });
    }
    for await (const bytes of logBytes(db, remote, active, file)) {
      await verify();
      if (!response.headersSent) {
        response.writeHead(200, {
          'content-type': 'application/octet-stream', 'cache-control': 'no-store',
          'x-content-type-options': 'nosniff', 'content-length': file.total - file.retainedFrom,
          'content-disposition': file.truncated ? 'attachment; filename="derivation-partial.log"' : 'attachment; filename="derivation.log"',
        });
      }
      if (!response.write(bytes)) await once(response, 'drain', { signal: active });
    }
    if (!response.headersSent) throw new HttpError(404, 'Output no longer available');
    response.end();
  } catch (error) {
    if (error.status) throw error;
    throw new HttpError(503, 'Log data temporarily unavailable');
  }
}
