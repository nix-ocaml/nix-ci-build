import assert from 'node:assert/strict';
import { appendFile, link, mkdir, mkdtemp, rename, rm, symlink, truncate, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { LogWatcher } from './log-watch.mjs';
import { allowLogs, LOG_BYTES } from './logs.mjs';

const drv = name => '/nix/store/' + 'a'.repeat(32) + '-' + name + '.drv';

async function fixture(t, options = {}) {
  const directory = await mkdtemp(join(tmpdir(), 'nix-ci-log-watch-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const logs = join(directory, 'logs');
  const file = name => join(logs, drv(name).split('/').pop() + '.log');
  const events = [];
  const watcher = new LogWatcher({ directory, emit: event => events.push(event),
    ready: () => true, onWarning: assert.fail, ...options });
  const observe = name => watcher.observe({ kind: 'activity_start', activityType: 'build', drvPath: drv(name) });
  return { directory, logs, file, events, watcher, observe };
}

test('automatic logs are limited to local builds and trusted Actions events', () => {
  assert.equal(allowLogs({}), true);
  const env = { GITHUB_ACTIONS: 'true', GITHUB_EVENT_NAME: 'pull_request', GITHUB_REPOSITORY_ID: '22' };
  const event = { pull_request: { head: { repo: { id: 22 } } } };
  assert.equal(allowLogs(env, event), true);
  assert.equal(allowLogs(env, {}), false);
  assert.equal(allowLogs({ ...env, GITHUB_REPOSITORY_ID: '10' }, event), false);
  for (const name of ['pull_request_target', 'workflow_run', 'unknown'])
    assert.equal(allowLogs({ ...env, GITHUB_EVENT_NAME: name }, event), false);
  for (const name of ['push', 'schedule', 'workflow_dispatch'])
    assert.equal(allowLogs({ ...env, GITHUB_EVENT_NAME: name }, {}), true);
});

test('only fresh regular logs of observed derivations reach a compatible collector', async t => {
  let ready = false;
  const { logs, file, events, watcher, observe } = await fixture(t, { ready: () => ready });
  await mkdir(logs);
  await writeFile(file('stale'), 'old log');
  await watcher.initialize();
  const unrelated = join(logs, 'request.log');
  await writeFile(unrelated, 'unrelated');
  await symlink(unrelated, file('symlink'));
  await link(unrelated, file('hardlink'));
  await writeFile(file('unobserved'), 'unobserved');
  await writeFile(file('download'), 'download');
  await writeFile(file('imported'), 'from another report');
  await writeFile(file('fresh'), 'new log');
  watcher.observe({ kind: 'phase', drvPath: drv('imported'), labels: { sourceStream: '1:events.jsonl:0' } });
  watcher.observe({ kind: 'activity_start', activityType: 'download', drvPath: drv('download') });
  watcher.observe({ kind: 'failure', drvPath: '/nix/store/../../request' });
  for (const name of ['fresh', 'stale', 'symlink', 'hardlink']) observe(name);
  await watcher.poll();
  assert.equal(events.length, 0);
  ready = true;
  await watcher.poll();
  assert.deepEqual(events.map(event => event.drvPath), [drv('fresh')]);
  await rename(logs, logs + '-moved');
  await symlink(logs + '-moved', logs);
  await appendFile(file('fresh'), 'do not read through a redirected directory');
  await watcher.poll(true);
  assert.equal(events.length, 1);
});

test('chunks preserve exact raw bytes, split UTF-8 and unfinished lines across polls', async t => {
  const { logs, file, events, watcher, observe } = await fixture(t);
  await watcher.initialize();
  await mkdir(logs);
  observe('raw');
  const first = Buffer.concat([Buffer.alloc(LOG_BYTES - 1, 97), Buffer.from([0xe2, 0x82])]);
  const rest = Buffer.concat([Buffer.from([0xac, 0, 255]), Buffer.from('\r\n\x1b[32mpassword=fixture\x1b[0m')]);
  await writeFile(file('raw'), first);
  await watcher.poll();
  await appendFile(file('raw'), rest);
  observe('raw');
  await watcher.poll(true);
  await watcher.poll(true);
  assert.deepEqual(events.map(e => e.logOffset), [0, LOG_BYTES, first.length]);
  for (const event of events) {
    assert.equal(event.kind, 'log_chunk');
    assert.equal(event.drvPath, drv('raw'));
    assert.ok(event.occurredAtMs > 0 && Buffer.isBuffer(event.logChunk) && event.logChunk.length <= LOG_BYTES);
  }
  assert.ok(Buffer.concat(events.map(e => e.logChunk)).equals(Buffer.concat([first, rest])));
});

test('replacement, truncation and truncate-then-regrow restart at offset zero', async t => {
  const { logs, file, events, watcher } = await fixture(t);
  await watcher.initialize();
  await mkdir(logs);
  watcher.observe({ kind: 'failure', drvPath: drv('retry') });
  const path = file('retry');
  await writeFile(path, 'original');
  await watcher.poll(true);
  await writeFile(file('next'), 'original in a different file');
  await rename(file('next'), path);
  await watcher.poll(true);
  await writeFile(path, 'short');
  await watcher.poll(true);
  await writeFile(path, 'longer replacement');
  await watcher.poll(true);
  await truncate(path, 0);
  await watcher.poll(true);
  await watcher.poll(true);
  await appendFile(path, 'again');
  await watcher.poll(true);
  assert.deepEqual(events.map(e => [e.logOffset, e.logChunk.toString()]), [
    [0, 'original'], [0, 'original in a different file'], [0, 'short'], [0, 'longer replacement'], [0, ''], [0, 'again'],
  ]);
});

test('a blocked spool retries the first unaccepted byte', async t => {
  const offsets = [];
  const { logs, file, watcher, observe } = await fixture(t, { emit: async event => {
    offsets.push(event.logOffset);
    return offsets.length !== 2;
  } });
  await watcher.initialize();
  await mkdir(logs);
  observe('busy');
  await writeFile(file('busy'), Buffer.alloc(2 * LOG_BYTES + 10));
  assert.equal(await watcher.poll(), false);
  assert.deepEqual(offsets, [0, LOG_BYTES]);
  await watcher.poll(true);
  assert.deepEqual(offsets, [0, LOG_BYTES, LOG_BYTES, 2 * LOG_BYTES]);
});

test('live polls rotate fairly and the final poll drains all files regardless of count or size', async t => {
  const names = new Set();
  let bytes = 0;
  const { logs, file, watcher, observe } = await fixture(t, { emit: event => {
    names.add(event.drvPath);
    if (event.drvPath === drv('large')) {
      assert.equal(event.logOffset, bytes);
      bytes += event.logChunk.length;
    }
  } });
  await watcher.initialize();
  await mkdir(logs);
  observe('large');
  const size = 25 * 1024 * 1024 + 1;
  await writeFile(file('large'), '');
  await truncate(file('large'), size);
  for (let i = 0; i < 260; ++i) observe(i);
  await writeFile(file(0), 'first');
  await writeFile(file(259), 'last');
  await watcher.poll();
  assert.ok(bytes > 0 && bytes < size);
  await watcher.poll();
  assert.ok(names.has(drv(0)));
  await watcher.poll(true);
  assert.equal(names.size, 3);
  assert.ok(names.has(drv(259)));
  assert.equal(bytes, size);
});
