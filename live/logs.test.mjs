import test from 'node:test';
import assert from 'node:assert/strict';
import { appendFile, link, mkdir, mkdtemp, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { allowLogs, LOG_BYTES, redactLog, secretValues } from './logs.mjs';
import { LogWatcher } from './log-watch.mjs';
import { expireLogs, readLog } from './log-store.mjs';
import { runWrapped } from './run.mjs';
import { startCollector } from './server.mjs';
import { EventStore } from './store.mjs';
import { logDiff, logLines } from './web/log.js';

const drv = name => '/nix/store/' + 'a'.repeat(32) + '-' + name + '.drv';
const path = drv('hello');
const logFile = name => drv(name).split('/').pop() + '.log';

async function directory(t) {
  const path = await mkdtemp(join(tmpdir(), 'nix-ci-logs-'));
  t.after(() => rm(path, { recursive: true, force: true }));
  return path;
}

test('logs require explicit opt-in and a known same-repository pull request head', () => {
  const env = { GITHUB_ACTIONS: 'true', GITHUB_EVENT_NAME: 'pull_request', GITHUB_REPOSITORY_ID: '22' };
  const event = { pull_request: { head: { repo: { id: 22 } } } };
  assert.equal(allowLogs(env, event), false);
  env.NIX_CI_LIVE_LOGS = '1';
  assert.equal(allowLogs(env, event), true);
  assert.equal(allowLogs(env, {}), false);
  assert.equal(allowLogs({ ...env, GITHUB_REPOSITORY_ID: '10' }, event), false);
  assert.equal(allowLogs({ ...env, GITHUB_EVENT_NAME: 'pull_request_target' }, event), false);
});

test('mask visible secrets and remove terminal commands while retaining basic colors', () => {
  const text = redactLog([
    'token="bad value"', 'Authorization: Bearer sensitive', 'https://sensitive@example.org',
    'ghp_abcdefghij', 'p\x1b[32mass\x1b[0mword=abc', 'from env foobar', '-----BEGIN PRIVATE KEY-----',
    'another key line', '-----END PRIVATE KEY-----', '\x1b[31mError\x1b[0m', '\x1b]0;rename\x07safe',
  ].join('\n'), secretValues({ MY_SECRET: 'foobar' }));
  assert.equal(text, '***\n'.repeat(9) + '\x1b[31mError\x1b[0m\nsafe');
});

test('watcher emits complete new build lines, skips symlinks, hardlinks, stale and unrelated files', async t => {
  const root = await directory(t);
  const dir = join(root, 'logs');
  await mkdir(dir);
  await writeFile(join(dir, logFile('old')), 'stale\n');
  const events = [];
  let ready = false;
  const watcher = new LogWatcher({ directory: root, secrets: [], emit: e => events.push(e), ready: () => ready, onWarning: assert.fail });
  await watcher.initialize();
  await writeFile(join(dir, 'request.log'), 'private\n');
  await writeFile(join(dir, logFile('unobserved')), 'unrelated\n');
  await symlink(join(dir, 'request.log'), join(dir, logFile('symlink')));
  await link(join(dir, 'request.log'), join(dir, logFile('hardlink')));
  await writeFile(join(dir, logFile('hello')), 'start\nsecr');
  for (const name of ['old', 'symlink', 'hardlink', 'hello']) watcher.observe({ kind: 'activity_start', activityType: 'build', drvPath: drv(name) });
  await watcher.poll(false);
  assert.equal(events.length, 0);
  ready = true;
  await watcher.poll(false);
  assert.deepEqual(events.map(e => e.logTail), ['start\n']);
  await appendFile(join(dir, logFile('hello')), 'et=foo\nfinal');
  await watcher.poll(true);
  assert.deepEqual(events.map(e => e.logTail), ['start\n', 'start\n***\nfinal']);
  await writeFile(join(dir, logFile('hello')), 'oversize'.repeat(LOG_BYTES) + '\nlast line\n');
  await watcher.poll(true);
  assert.equal(events.at(-1).logTail, 'last line\n');
  assert.equal(events.at(-1).logTruncated, true);
});

const raw = JSON.stringify({ type: 'activity-start', state: 'building', drvPath: path }) + '\n';
const child = [
  'const fs = require("node:fs");',
  'fs.mkdirSync("report/logs");',
  'fs.writeFileSync("report/events.jsonl", ' + JSON.stringify(raw) + ');',
  'fs.writeFileSync("report/logs/' + logFile('hello') + '", "hello log\\n" + process.env.MY_PASSWORD + "\\n");',
  'process.exitCode = 1;',
].join('\n');

test('real wrapper publishes redacted log observations separately from the run API over authenticated gRPC', async t => {
  const root = await directory(t);
  const token = 'a'.repeat(64);
  const tokenFile = join(root, 'token');
  await writeFile(tokenFile, token, { mode: 0o600 });
  const collector = await startCollector({
    databasePath: ':memory:', httpPort: 0, grpcPort: 0, logs: true,
    auth: { mode: 'dev', tokenFile, repositories: ['local/build'] },
  });
  t.after(() => collector.close());
  const result = await runWrapped({
    command: process.execPath, args: ['-e', child], cwd: root, runId: '10', jobId: 'job',
    token: async () => token, endpoint: collector.grpcAddress, logger() {},
    env: { NIX_CI_LIVE_LOGS: '1', MY_PASSWORD: 'hidden-value' },
  });
  assert.equal(result.exitCode, 1);
  assert.equal(result.pending, 0);
  const key = 'github:local/build:10:1';
  const url = collector.httpAddress + '/api/runs/' + encodeURIComponent(key);
  const details = await fetch(url + '?log=' + encodeURIComponent(path) + '&job=job');
  assert.equal(details.headers.get('cache-control'), 'no-store');
  assert.equal((await details.json()).log.text, 'hello log\n***\n');
  assert.equal((await (await fetch(url + '?log=' + encodeURIComponent(path) + '&job=other')).json()).log, null);
  assert.doesNotMatch(await (await fetch(url)).text(), /hello log|hidden-value|log_tail/);
  assert.doesNotMatch(JSON.stringify(collector.store.db.prepare('SELECT event FROM events').all()), /hello log|hidden-value/);
});

test('an older collector never receives logs even when enabled in the wrapper', async t => {
  const root = await directory(t);
  const observed = [];
  const result = await runWrapped({
    command: process.execPath, args: ['-e', child], cwd: root, endpoint: 'unused',
    env: { NIX_CI_LIVE_LOGS: '1' }, transportFactory: () => ({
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
  assert.doesNotMatch(JSON.stringify(observed), /hello log|log_tail/);
});

test('receipts prevent conflicting retries after replacement, truncation and expiry', t => {
  const registration = { invocationId: 'one', run: { repository: 'team/app', runId: '7', runAttempt: 1 }, job: { jobId: 'build' } };
  const log = (sequence, logTail, drvPath = path) => ({ sequence, occurredAtMs: 1000, kind: 'log_tail', logTail, drvPath });
  const batch = (...events) => ({ invocationId: 'one', streamId: 'stream', events });
  for (const logs of [true, false]) {
    const store = new EventStore(':memory:', { logs, now: () => 1000 });
    t.after(() => store.close());
    const { runKey } = store.register(registration);
    const read = () => readLog(store.db, runKey, path, null, 1000);
    const first = batch(log(1, 'visible\npassword=secret'));
    assert.equal(store.append(first).changed, false);
    assert.equal(read()?.text, logs ? 'visible\n***' : undefined);
    assert.equal(store.append(first).lastSequence, 1);
    assert.throws(() => store.append(batch(log(2, 'x'.repeat(LOG_BYTES + 1)))), /Invalid derivation log/);
    assert.throws(() => store.append(batch(log(2, 'unsafe', '/tmp/a.drv'))), /Invalid derivation log/);
    assert.throws(() => store.append(batch(log(2, 'aborted'), log(4, 'gap'))), /gap/);
    assert.equal(read()?.text, logs ? 'visible\n***' : undefined);
    store.append(batch(log(2, 'second')));
    assert.equal(read()?.text, logs ? 'second' : undefined);
    store.append(batch(...Array.from({ length: 256 }, (_, i) => log(i + 3, 'ok', drv(i)))));
    assert.equal(read(), null);
    assert.equal(store.db.prepare('SELECT count(*) n FROM log_tails').get().n, logs ? 256 : 0);
    expireLogs(store.db, 8 * 24 * 3600 * 1000);
    assert.equal(store.db.prepare('SELECT count(*) n FROM log_tails').get().n, 0);
    assert.equal(store.append(first).lastSequence, 258);
    assert.throws(() => store.append(batch(log(1, 'different'))), /Conflicting/);
    assert.deepEqual(store.events(runKey), []);
  }
});

test('log viewer compares visible ANSI text and bounds the diff for noisy output', () => {
  const baseline = logLines('start\nold\nstart\n');
  const current = logLines('\x1b[91mstart\x1b[0m\nnew\nstart\n');
  assert.equal(current.rows[0].parts[0].color, 1);
  assert.deepEqual(logDiff(baseline.rows, current.rows).map(row => [row.change, row.text]), [
    [undefined, 'start'], ['removed', 'old'], ['added', 'new'], [undefined, 'start'],
  ]);
  assert.equal(logLines('\n'.repeat(LOG_BYTES)).rows.length, 1000);
});
