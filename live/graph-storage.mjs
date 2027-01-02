import { zstdDecompressSync } from 'node:zlib';
import { AwsClient } from 'aws4fetch';
import { digest } from './evidence.mjs';

// No ambient AWS credentials: a package cache can be public, whereas a
// derivation graph can belong to a private repository.
export function graphStorageFromEnv(env, request = fetch) {
  const base = env.NIX_CI_LIVE_GRAPH_URL;
  const accessKeyId = env.NIX_CI_LIVE_GRAPH_ACCESS_KEY_ID;
  const secretAccessKey = env.NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY;
  if (!base && !accessKeyId && !secretAccessKey) return null;
  if (!base || !accessKeyId || !secretAccessKey) throw new Error('Incomplete graph storage configuration');
  const url = new URL(base.endsWith('/') ? base : base + '/');
  if (url.protocol !== 'https:' || url.username || url.password || url.search || url.hash)
    throw new Error('Expected a private HTTPS bucket URL without credentials, query or fragment');
  const signer = new AwsClient({ service: 's3', region: env.NIX_CI_LIVE_GRAPH_REGION || 'auto', accessKeyId, secretAccessKey });
  const send = async (method, key, signal, body) => {
    const target = new URL(key, url);
    const headers = body ? { 'if-none-match': '*', 'content-type': 'application/zstd' } : {};
    const signed = await signer.sign(target, { method, headers, body, redirect: 'error',
      signal: AbortSignal.any([signal, AbortSignal.timeout(15000)]) });
    return request(signed);
  };
  const storage = (key, namespace) => ({
    namespace,
    async put(id, data, signal) {
      const response = await send('PUT', key(id), signal, data);
      await response.body?.cancel();
      if (!response.ok && response.status !== 412) throw new Error('Block upload failed');
    },
    async get(id, signal) {
      const response = await send('GET', key(id), signal);
      if (!response.ok) {
        await response.body?.cancel();
        throw new Error('Block download failed');
      }
      let length = 0;
      const chunks = [];
      for await (const chunk of response.body) {
        length += chunk.length;
        if (length > 2 * 1024 * 1024) throw new Error('Oversized block');
        chunks.push(chunk);
      }
      return Buffer.concat(chunks);
    },
  });
  return {
    ...storage(id => 'graphs/v1/' + id + '.json.zst', digest(url.href)),
    logs: storage(id => 'logs/v1/' + id + '.zst', digest(url.href + 'logs/v1/')),
  };
}

function decode(id, data) {
  const json = zstdDecompressSync(data, { maxOutputLength: 1024 * 1024 });
  if (digest(json) !== id) throw new Error('Invalid graph block');
  return json;
}

export async function readBlock(db, remote, id, signal) {
  const row = db.prepare('SELECT data, remote FROM graph_blocks WHERE id = ?').get(id);
  if (row?.data) return decode(id, row.data);
  if (!row || !remote || remote.namespace !== row.remote) throw new Error('Missing graph storage');
  return decode(id, await remote.get(id, signal));
}

// SQLite is the durable upload queue. A crash before the final update simply
// retries the conditional PUT. Verify the content even on a pre-existing key.
export async function offloadBlock(db, remote, signal) {
  const row = db.prepare('SELECT id, data FROM graph_blocks WHERE data IS NOT NULL LIMIT 1').get();
  if (!row) return false;
  await remote.put(row.id, row.data, signal);
  decode(row.id, await remote.get(row.id, signal));
  signal.throwIfAborted();
  db.prepare('UPDATE graph_blocks SET remote = ?, data = NULL WHERE id = ?').run(remote.namespace, row.id);
  return true;
}

export function startOffload(db, remote, onWarning = console.warn, upload = offloadBlock) {
  if (!remote) return async () => {};
  const controller = new AbortController();
  const { signal } = controller;
  let timer, pending, failures = 0;
  async function pass() {
    try {
      for (let i = 0; i < 32 && !signal.aborted; i++) {
        if (!await upload(db, remote, signal)) break;
      }
      failures = 0;
    } catch {
      if (!signal.aborted && ++failures === 1) onWarning((upload === offloadBlock ? 'Graph' : 'Log') + ' upload failed. Keeping local blocks and retrying.');
    }
    if (!signal.aborted) {
      timer = setTimeout(schedule, Math.min(300000, 5000 * 2 ** failures));
      timer.unref();
    }
  }
  function schedule() { pending = pass(); }
  schedule();
  return async () => { clearTimeout(timer); controller.abort(); await pending; };
}
