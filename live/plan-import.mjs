import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { createInterface } from 'node:readline';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';
import { matrixEvents } from './normalize.mjs';

const importer = fileURLToPath(new URL('./plan-import/target/release/nix-ci-plan-import', import.meta.url));

// The importer only sees a JSON stream. No App credentials, GitHub job
// identity, database handle or archive-controlled filesystem paths.
export async function readPlan(stream, signal) {
  signal?.throwIfAborted();
  const child = spawn(importer, [], {
    env: {}, stdio: ['pipe', 'pipe', 'ignore'], timeout: 30_000, killSignal: 'SIGKILL',
  });
  const blocks = new Map();
  const chunks = [];
  let summary;
  async function consume() {
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    for await (const line of lines) {
      if (summary) throw new Error('Data after plan summary');
      const row = JSON.parse(line);
      if (row.planId) {
        summary = row;
        continue;
      }
      const { rootCache, derivations, id, count, data } = row;
      if (derivations) chunks.push({ derivations, rootCache });
      else {
        blocks.set(id, Buffer.from(data, 'base64'));
        chunks.push({ derivationBlock: { id, count }, rootCache });
      }
    }
  }
  const closed = once(child, 'close');
  const kill = () => child.kill('SIGKILL');
  signal?.addEventListener('abort', kill, { once: true });
  try {
    const [[status]] = await Promise.all([closed, pipeline(stream, child.stdin, { signal }), consume()]);
    if (status !== 0 || !summary) throw new Error('Invalid or incomplete execution plan');
    return { ...summary, chunks, blocks };
  } finally {
    signal?.removeEventListener('abort', kill);
    if (child.exitCode === null && child.signalCode === null) kill();
    await closed;
  }
}

export function planEvents({ planId, groups, runners, hits, total, chunks }, occurredAtMs) {
  const base = { occurredAtMs, entityId: planId, labels: { sourceStream: 'execution-plan.json', planId } };
  return [
    ...(total ? [{ ...base, kind: 'plan_summary', current: hits, total }] : []),
    ...matrixEvents(groups, runners, base),
    ...chunks.map(({ rootCache, ...data }) => ({
      ...base, kind: 'plan', ...data,
      labels: { ...base.labels, dictionaryVersion: '2', ...(rootCache && { rootCache }) },
    })),
  ];
}
