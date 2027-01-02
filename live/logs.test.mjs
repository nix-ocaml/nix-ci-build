import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { zstdCompressSync } from 'node:zlib';
import { LOG_BYTES } from './logs.mjs';
import { logBytes, logPage, lookupLog, offloadLogBlock, trimLogs } from './log-store.mjs';
import { graphStorageFromEnv } from './graph-storage.mjs';
import { runWrapped } from './run.mjs';
import { startCollector } from './server.mjs';
import { EventStore } from './store.mjs';

const drv = name => '/nix/store/' + 'a'.repeat(32) + '-' + name + '.drv';
const path = drv('hello');
const logFile = name => drv(name).split('/').pop() + '.log';

async function directory(t, output) {
  const path = await mkdtemp(join(tmpdir(), 'nix-ci-logs-'));
  t.after(() => rm(path, { recursive: true, force: true }));
  await writeFile(join(path, 'output'), output);
  return path;
}

const raw = JSON.stringify({ type: 'activity-start', state: 'building', drvPath: path }) + '\n';
const child = [
  'const fs = require("node:fs");',
  'fs.mkdirSync("report/logs");',
  'fs.writeFileSync("report/events.jsonl", ' + JSON.stringify(raw) + ');',
  'fs.copyFileSync("output", "report/logs/' + logFile('hello') + '");',
  'process.exitCode = 1;',
].join('\n');

test('authenticated gRPC sends original output automatically and keeps it separate from run details', async t => {
  // A page boundary falls inside the snowman.
  const output = 'token=example-diagnostic\n☃' + 'x'.repeat(2 * LOG_BYTES - 2);
  const root = await directory(t, output);
  const summary = join(root, 'summary');
  const token = 'a'.repeat(64);
  const tokenFile = join(root, 'token');
  await writeFile(tokenFile, token, { mode: 0o600 });
  const collector = await startCollector({
    databasePath: ':memory:', httpPort: 0, grpcPort: 0,
    auth: { mode: 'dev', tokenFile, repositories: ['local/build'] },
  });
  t.after(() => collector.close());
  const result = await runWrapped({
    command: process.execPath, args: ['-e', child], cwd: root, runId: '10', jobId: 'job',
    token: async () => token, endpoint: collector.grpcAddress, logger() {},
    env: { GITHUB_STEP_SUMMARY: summary },
  });
  assert.equal(result.exitCode, 1);
  assert.equal(result.pending, 0);
  const key = 'github:local/build:10:1';
  const url = collector.httpAddress + '/api/runs/' + encodeURIComponent(key);
  const log = url + '?log=' + encodeURIComponent(path);
  const page = async query => (await (await fetch(log + query)).json()).log;
  const details = await fetch(log + '&job=job');
  assert.equal(details.headers.get('cache-control'), 'no-store');
  const tail = (await details.json()).log;
  assert.equal(tail.total, Buffer.byteLength(output));
  assert.equal(tail.truncated, false);
  const first = await page('&before=' + tail.start);
  assert.equal(first.end, tail.start);
  assert.ok(first.text + tail.text === output);
  assert.equal((await page('&after=' + tail.end)).text, '');
  assert.equal(await page('&job=other'), null);
  assert.equal((await fetch(log + '&after=-1')).status, 400);
  assert.equal((await fetch(log + '&before=1&after=2')).status, 400);
  const download = await fetch(log + '&download=1');
  assert.equal(download.headers.get('content-type'), 'application/octet-stream');
  assert.match(download.headers.get('content-disposition'), /^attachment/);
  assert.ok(Buffer.from(await download.arrayBuffer()).equals(Buffer.from(output)));
  assert.doesNotMatch(await (await fetch(url)).text(), /example-diagnostic|log_chunk/);
  assert.doesNotMatch(JSON.stringify(collector.store.db.prepare('SELECT event FROM events').all()), /example-diagnostic|xxx/);
  assert.ok((await readFile(summary, 'utf8')).includes(collector.httpAddress + '/local/build/runs/10/attempts/1'));
});

test('an older collector never receives log chunks', async t => {
  const root = await directory(t, 'diagnostic');
  const observed = [];
  const result = await runWrapped({
    command: process.execPath, args: ['-e', child], cwd: root, endpoint: 'unused',
    env: {}, transportFactory: () => ({
      register: async () => ({}),
      publish: async batch => {
        observed.push(...batch.events);
        return { lastSequence: batch.events.at(-1).sequence };
      },
      close() {},
    }),
  });
  assert.equal(result.pending, 0);
  assert.ok(observed.some(e => e.kind === 'activity_start'));
  assert.doesNotMatch(JSON.stringify(observed), /diagnostic|log_chunk/);
});

const signal = new AbortController().signal;
const chunk = (sequence, logOffset, data) => ({
  sequence, occurredAtMs: 1000, kind: 'log_chunk', logOffset, drvPath: path, logChunk: Buffer.from(data),
});

function setup(t) {
  const store = new EventStore(':memory:', { now: () => 1000 });
  t.after(() => store.close());
  const { db } = store;
  const { runKey } = store.register({
    invocationId: 'one', run: { repository: 'team/app', runId: '7', runAttempt: 1 }, job: { jobId: 'build' },
  });
  const read = () => lookupLog(db, runKey, path, null);
  const bytes = async remote => Buffer.concat(await Array.fromAsync(logBytes(db, remote, signal, read())));
  const append = (...events) => store.append({ invocationId: 'one', streamId: 'stream', events });
  const pending = () => db.prepare("SELECT value FROM metadata WHERE key = 'log_pending_bytes'").get().value;
  return { store, db, runKey, read, bytes, append, pending };
}

test('log writes are transactional, replay-safe and invisible to the timeline even after replacement', async t => {
  const { store, runKey, read, bytes, append, pending } = setup(t);
  const revision = store.revision;
  const original = chunk(1, 0, 'line\n');
  assert.equal(append(original).changed, false);
  const { id } = read();
  assert.equal(append(original).lastSequence, 1);
  assert.throws(() => append(chunk(2, 5, Buffer.alloc(LOG_BYTES + 1))), /Invalid derivation log/);
  assert.throws(() => append({ ...chunk(2, 5, 'a'), drvPath: '/tmp/unsafe.drv' }), /Invalid derivation log/);
  assert.throws(() => append(chunk(2, 5, 'b'), chunk(3, 7, 'gap')), /offset/);
  assert.throws(() => append(chunk(2, 3, 'overlap')), /offset/);
  assert.equal((await bytes()).toString(), 'line\n');
  append(chunk(2, 0, 'new'));
  assert.notEqual(read().id, id);
  assert.equal(append(original).lastSequence, 2);
  assert.throws(() => append(chunk(1, 0, 'different')), /Conflicting/);
  assert.equal((await bytes()).toString(), 'new');
  assert.deepEqual(store.events(runKey), []);
  assert.equal(store.revision, revision);
  append(chunk(3, 0, ''));
  assert.equal(read(), null);
  assert.equal(pending(), 0);
});

test('a live cursor waits for a split UTF-8 character and crosses page boundaries once', async t => {
  const { db, read, append } = setup(t);
  const text = Buffer.from('a☃' + 'x'.repeat(2 * LOG_BYTES - 4) + '☃end');
  const page = after => logPage(db, null, signal, read(), { after });
  append(chunk(1, 0, text.subarray(0, 2)));
  const start = await page();
  assert.equal(start.text, 'a');
  assert.equal(start.end, 1);
  append(chunk(2, 2, text.subarray(2, LOG_BYTES)), chunk(3, LOG_BYTES, text.subarray(LOG_BYTES, 2 * LOG_BYTES)),
    chunk(4, 2 * LOG_BYTES, text.subarray(2 * LOG_BYTES)));
  const next = await page(start.end);
  const last = await page(next.end);
  assert.equal(last.text, '☃end');
  assert.ok(start.text + next.text + last.text === text.toString());
});

test('private storage verifies compressed log blocks before releasing local data, including on retries', async t => {
  const { db, read, append, pending, bytes } = setup(t);
  const output = Buffer.from([0, 1, 2, 255, 254, 0, 128]);
  append(chunk(1, 0, output));
  let stored, bad = true;
  const remote = graphStorageFromEnv({
    NIX_CI_LIVE_GRAPH_URL: 'https://private.example/bucket/',
    NIX_CI_LIVE_GRAPH_ACCESS_KEY_ID: 'fixture', NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY: 'fixture',
  }, async req => {
    assert.match(req.url, /^https:\/\/private\.example\/bucket\/logs\/v1\/[a-f0-9]{64}\.zst$/);
    if (req.method === 'PUT') {
      assert.equal(req.headers.get('if-none-match'), '*');
      if (stored) return new Response(null, { status: 412 });
      stored = await req.arrayBuffer();
      return new Response(null);
    }
    return new Response(bad ? zstdCompressSync(Buffer.from('wrong')) : stored);
  }).logs;
  assert.equal(await offloadLogBlock(db, remote, signal, 1000), false);
  await assert.rejects(offloadLogBlock(db, remote, signal, 32000), /Invalid log block/);
  assert.ok(pending() > 0);
  assert.deepEqual(await bytes(), output);
  bad = false;
  assert.ok(await offloadLogBlock(db, remote, signal, 32000));
  assert.equal(pending(), 0);
  assert.equal(db.prepare('SELECT data FROM log_blocks').get().data, null);
  assert.deepEqual(await bytes(remote), output);
  await assert.rejects(bytes({ ...remote, namespace: 'other' }), /Missing log block/);
  append(chunk(2, output.length, 'more'));
  assert.equal(read().total, output.length + 4);
  assert.deepEqual(await bytes(remote), Buffer.concat([output, Buffer.from('more')]));
});

test('a block growing during upload stays local, and local eviction is explicit', async t => {
  const { db, read, append, bytes, pending } = setup(t);
  append(chunk(1, 0, 'first'));
  let saved;
  const remote = {
    namespace: 'bucket',
    put: async (_, data) => { saved = data; append(chunk(2, 5, ' second')); },
    get: async () => saved,
  };
  await offloadLogBlock(db, remote, signal, 32000);
  assert.equal((await bytes()).toString(), 'first second');
  trimLogs(db, 1);
  assert.equal(pending(), 0);
  append(chunk(3, 12, ' third'));
  assert.equal(read().truncated, true);
  assert.equal(read().retainedFrom, 12);
  assert.equal((await bytes()).toString(), ' third');
});
