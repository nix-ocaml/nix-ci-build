import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import * as sqlite from 'node:sqlite';
import { LOG_BYTES } from './logs.mjs';
import { runWrapped } from './run.mjs';
import { startCollector } from './ci/collector.mjs';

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
    databasePath: join(root, 'events.sqlite'), httpPort: 0, grpcPort: 0,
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
  const db = new (sqlite.Database || sqlite.DatabaseSync)(join(root, 'events.sqlite'), { readOnly: true });
  try {
    assert.doesNotMatch(JSON.stringify(db.prepare('SELECT event FROM events').all()), /example-diagnostic|xxx/);
  } finally { db.close(); }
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
