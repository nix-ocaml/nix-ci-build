import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setImmediate as yieldTurn } from 'node:timers/promises';
import { EventStore } from './store.mjs';
import { startCollector } from './server.mjs';
import { normalizeManifest } from './normalize.mjs';
import { Packages } from './packages.mjs';

const now = () => 100000;
const system = 'aarch64-linux';
const registration = (id, change = {}) => ({
  invocationId: 'job-' + id,
  run: { repository: 'example/packages', repositoryId: '21', workflow: 'CI',
    runId: String(id), runAttempt: 1, startedAtMs: id * 1000, ...change },
  job: { jobId: 'worker', system },
});
const pkg = (path, name = path, attrs = [name]) => ({
  drvPath: path, system, name, attributes: attrs, dependencies: [], outputs: ['/out/' + path],
});
const events = records => records.map((event, i) => ({ sequence: i + 1, occurredAtMs: i + 1, ...event }));
function publish(store, id, records, change) {
  const input = registration(id, change);
  const { runKey } = store.register(input);
  store.append({ invocationId: input.invocationId, streamId: 'worker', events: events(records) });
  return store.run(runKey);
}
function explorer(store, remote, signal = new AbortController().signal) {
  const service = new Packages(store, { now, remote, signal });
  const query = (run, params, ids = new Set(['21'])) => service.query(run, new URLSearchParams(params), ids);
  return { query, idle: () => service.index.queue };
}

test('the run API searches exact run evidence and distinguishes requests, builds, downloads and missing inputs', async t => {
  const collector = await startCollector({ databasePath: ':memory:', now, grpcPort: 0, httpPort: 0,
    auth: { mode: 'oidc', audience: 'test', repositories: ['example/packages'] } });
  t.after(() => collector.close());
  const { store } = collector;
  const path = '/nix/store/1abc-tool.drv';
  const run = publish(store, 3, [
    { kind: 'plan_summary', current: 2, total: 4 },
    { kind: 'plan', derivations: [
      { ...pkg(path, 'tool', ['My.Alias']), dependencies: ['lib', 'absent'] }, pkg('lib'), pkg('substitute'), pkg('pending'),
    ] },
    { kind: 'job', drvPath: 'lib', status: 'built', durationSeconds: 99 },
    { kind: 'job', drvPath: 'cache-hit', status: 'cached', durationSeconds: 55 },
    { kind: 'activity_snapshot', activityType: 'download', drvPath: 'substitute', status: 'cached', durationSeconds: 2 },
    { kind: 'activity_snapshot', activityType: 'download', drvPath: path, status: 'cached', startedAtMs: 20, durationSeconds: 1 },
    { kind: 'activity_snapshot', activityType: 'build', drvPath: path, status: 'built', startedAtMs: 30, durationSeconds: 12,
      labels: { buildSeconds: '7.5' } },
    { kind: 'invocation_finish', terminal: true, status: 'success' },
  ]);
  const url = collector.httpAddress + '/api/runs/' + encodeURIComponent(run.id);
  const get = async params => {
    const response = await fetch(url + '?' + new URLSearchParams(params));
    assert.equal(response.status, 200);
    assert.equal(response.headers.get('cache-control'), 'no-store');
    return response.json();
  };
  const list = await get({ packages: '', sort: 'duration', limit: 2 });
  assert.equal(list.total, 5);
  assert.deepEqual(list.items.map(p => [p.status, p.durationSeconds]), [['built', 7.5], ['downloaded', 2]]);
  assert.deepEqual(list.items[0].evidence, ['download', 'build']);
  assert.deepEqual(list.systems, [system]);
  for (const q of ['my.alias', '1ABC-', 'Tool']) {
    assert.equal((await get({ packages: '', q, system, status: 'built' })).matched, 1);
  }
  const detail = (await get({ package: path })).package;
  assert.deepEqual(detail.dependencies, ['lib', 'absent']);
  assert.deepEqual(detail.inputs.map(item => item.drvPath), ['lib']);
  assert.equal(detail.inputs[0].status, 'success');
  assert.equal(detail.inputs[0].durationSeconds, null);
  assert.deepEqual((await get({ package: 'lib' })).package.reverseDependencies, [path]);
  const cached = (await get({ package: 'cache-hit' })).package;
  assert.equal(cached.status, 'cached');
  assert.equal(cached.cachedAtPlanning, false);
  assert.equal(cached.hasMetadata, false);
  assert.equal(cached.dependencies, undefined);
  assert.equal(cached.durationSeconds, null);
  assert.equal((await get({ package: 'pending' })).package.status, 'unknown');
  assert.equal((await get({ package: 'absent' })).package, null);
  assert.equal((await fetch(url + '?packages&offset=-1')).status, 400);
  assert.equal((await fetch(url + '?packages&limit=101')).status, 400);
  assert.equal((await fetch(url + '?packages', { method: 'POST' })).status, 405);
  assert.equal((await fetch(url + 'x?packages')).status, 404);
});

test('history finds unique matches across versions and rejects other repositories, workflows and later attempts', async t => {
  const store = new EventStore(':memory:', { now });
  t.after(() => store.close());
  const { query } = explorer(store);
  const records = (...derivations) => [{ kind: 'plan', derivations }];
  const sample = pkg('latest', 'tool-v3', ['tool']);
  const runs = [];
  for (let i = 1; i <= 9; i++) runs.push(publish(store, i, records(sample)));
  publish(store, 10, records({ ...sample, system: 'other', drvPath: 'different-system' }));
  publish(store, 11, records(pkg('one', 'tool-v1', ['tool']), pkg('two', 'tool-v2', ['tool'])));
  publish(store, 12, records(pkg('older', 'tool-v2', ['tool'])));
  publish(store, 13, records(pkg('previous', sample.name)));
  const prior = publish(store, 14, records(sample));
  const current = publish(store, 15, records(sample), { runId: '14', runAttempt: 2 });
  const hidden = publish(store, 16, records(pkg('private')), { startedAtMs: 14999, repositoryId: '22', repository: 'example/other' });
  const unrelated = publish(store, 17, records(sample), { startedAtMs: 14999, workflow: 'Release' });
  const future = publish(store, 18, records(sample));
  const request = { package: sample.drvPath };
  const result = await query(current, request);
  assert.equal(result.history.length, 10);
  assert.equal(result.historyTruncated, true);
  assert.equal(result.baseline.run.id, prior.id);
  assert.deepEqual(result.history.slice(0, 5).map(entry => entry.match), ['path', 'name', 'attribute', 'ambiguous', 'missing']);
  assert.equal(result.history[3].package, null);
  assert.equal(result.history[4].package, null);
  const older = await query(current, { ...request, baseline: runs[0].id });
  assert.equal(older.baseline.run.id, runs[0].id);
  assert.deepEqual(older.baseline.package.outputs, sample.outputs);
  await assert.rejects(query(hidden, { packages: '' }), { status: 404 });
  await assert.rejects(query(current, request, new Set()), { status: 404 });
  for (const other of [hidden, unrelated, future, current]) {
    await assert.rejects(query(current, { ...request, baseline: other.id }, new Set(['21', '22'])), { status: 404 });
  }
});

test('workflow start determines history even when older attempts were discovered later', async t => {
  const store = new EventStore(':memory:', { now });
  t.after(() => store.close());
  const { query } = explorer(store);
  function run(id, startedAt) {
    const item = publish(store, id, [{ kind: 'plan', derivations: [pkg('path')] }], { startedAtMs: undefined });
    store.updateGithub(item.id, { run: { id: String(id), attempt: 1, startedAt, status: 'completed' } });
    return item;
  }
  const current = run(2, 4000);
  run(3, 5000);
  const older = run(1, 3000);
  const result = await query(current, { package: 'path', baseline: older.id });
  assert.deepEqual(result.history.map(entry => entry.run.id), [older.id]);
  assert.equal(result.baseline.run.startedAt, 3);
});

test('offloaded archives are indexed once, shared across attempts and readable after restart and storage outages', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'live-packages-'));
  const database = join(dir, 'events.sqlite');
  let store = new EventStore(database, { now });
  t.after(async () => { store.close(); await rm(dir, { recursive: true, force: true }); });
  const count = 8;
  const size = 160;
  const blocks = Array.from({ length: count }, (_, i) => ({
    kind: 'plan', derivations: Array.from({ length: size }, (_, j) => ({
      ...pkg('path-' + i + '-' + j), dependencies: i ? ['path-0-0'] : [],
    })),
  }));
  function archive(id) {
    const input = registration(id);
    const { runKey } = store.upsertRun(input.run);
    store.saveArtifact(runKey, id, [{ registration: input, events: events([
      { kind: 'plan_summary', current: count * size, total: count * size },
      ...blocks, { kind: 'invocation_finish', terminal: true, status: 'success' },
    ]) }]);
    return store.run(runKey);
  }
  const previous = archive(1), current = archive(2);
  const remoteData = new Map(store.db.prepare('SELECT id,data FROM graph_blocks').all().map(row => [row.id, row.data]));
  assert.equal(remoteData.size, count);
  store.db.exec("UPDATE graph_blocks SET data = NULL, remote = 'private'");
  let reads = 0, concurrent = 0, peak = 0, outage = false;
  const remote = { namespace: 'private', async get(id) {
    reads++;
    peak = Math.max(peak, ++concurrent);
    await yieldTurn();
    concurrent--;
    if (outage) throw new Error('private-credentials');
    return remoteData.get(id);
  } };
  const first = explorer(store, remote);
  const filter = { packages: '', offset: 30, limit: 5, status: 'cached' };
  assert.equal((await first.query(current, filter)).pending, true);
  assert.equal((await first.query(previous, filter)).pending, true);
  await first.idle();
  assert.equal(reads, count);
  assert.equal(peak, 4);
  const page = await first.query(current, filter);
  assert.equal(page.pending, false);
  assert.equal(page.matched, count * size);
  assert.ok(page.items.every(item => item.cachedAtPlanning && item.durationSeconds === null));
  assert.equal(page.items.length, 5);
  assert.equal(store.db.prepare('SELECT COUNT(*) AS n FROM package_index_pages').get().n, 2);
  store.close();
  store = new EventStore(database, { now });
  const next = explorer(store, remote);
  assert.deepEqual(await next.query(current, filter), page);
  assert.equal(reads, count);
  const details = await next.query(current, { package: 'path-0-0' });
  assert.deepEqual(details.package.dependencies, []);
  assert.equal(details.package.reverseDependencyCount, (count - 1) * size);
  assert.equal(details.baseline.package.reverseDependencies.length, 500);
  assert.equal(details.package.truncated, true);
  assert.equal(reads, count + 1);
  outage = true;
  const partial = await next.query(current, { package: 'path-1-0' });
  assert.equal(partial.pending, false);
  assert.equal(partial.unavailable, true);
  assert.equal(partial.package.hasMetadata, false);
  assert.doesNotMatch(JSON.stringify(partial), /private-credentials/);
  assert.deepEqual(await next.query(current, filter), page);
  // A damaged cache can be rebuilt from the authoritative blocks.
  outage = false;
  store.db.exec("UPDATE package_index_pages SET data = X'ff' WHERE page = 1");
  const retry = explorer(store, remote);
  assert.equal((await retry.query(current, filter)).pending, true);
  await retry.idle();
  assert.deepEqual(await retry.query(current, filter), page);
  // A cold miss with unavailable blocks must terminate polling and retry
  // later without committing an incomplete index.
  outage = true;
  store.db.exec('DELETE FROM package_index_pages');
  const cold = explorer(store, remote);
  assert.equal((await cold.query(current, filter)).pending, true);
  await cold.idle();
  const missing = await cold.query(current, filter);
  assert.equal(missing.pending, false);
  assert.equal(missing.unavailable, true);
  assert.equal(store.db.prepare('SELECT COUNT(*) AS n FROM package_index_pages').get().n, 0);
});

test('a stalled graph read leaves health checks available and is cancelled on shutdown', { timeout: 5000 }, async t => {
  const started = Promise.withResolvers();
  const remote = {
    namespace: 'private',
    async get(id, signal) {
      started.resolve(signal);
      await new Promise((resolve, reject) => signal.addEventListener('abort', () => reject(signal.reason), { once: true }));
    },
  };
  const collector = await startCollector({ databasePath: ':memory:', now, grpcPort: 0, httpPort: 0, graphStorage: remote,
    auth: { mode: 'oidc', audience: 'test', repositories: ['example/packages'] } });
  t.after(() => collector.close());
  const run = publish(collector.store, 4, [{ kind: 'plan', derivations: Array.from({ length: 100 }, (_, i) => pkg('name-' + i)) }]);
  collector.store.db.exec("UPDATE graph_blocks SET data = NULL, remote = 'private'");
  const url = collector.httpAddress + '/api/runs/' + encodeURIComponent(run.id);
  assert.equal((await (await fetch(url + '?packages')).json()).pending, true);
  const signal = await started.promise;
  assert.equal((await fetch(collector.httpAddress + '/healthz')).status, 200);
  assert.equal((await fetch(url)).status, 200);
  await collector.close();
  assert.equal(signal.aborted, true);
});

test('late live events refresh package results without changing stream cursors', async t => {
  const store = new EventStore(':memory:', { now });
  t.after(() => store.close());
  const { query } = explorer(store);
  const run = publish(store, 8, [{ kind: 'invocation_start' }, { kind: 'plan', derivations: [pkg('path')] }]);
  const select = { package: 'path' };
  assert.equal((await query(run, select)).package.status, 'planned');
  const update = { invocationId: 'job-8', streamId: 'worker', events: [
    { kind: 'failure', drvPath: 'path', occurredAtMs: 1000, sequence: 3 },
  ] };
  store.append(update);
  assert.equal((await query(run, select)).package.status, 'failed');
  assert.equal(store.append(update).changed, false);
});

test('partial cache evidence follows requested outputs across plan blocks without changing graph identity', async t => {
  const store = new EventStore(':memory:', { now });
  t.after(() => store.close());
  const graph = Object.fromEntries(Array.from({ length: 145 }, (_, i) => [
    'pkg-' + i, { name: 'lib-' + i, system, outputs: { out: 'out-' + i, dev: 'dev-' + i } },
  ]));
  const roots = Object.keys(graph).map(drvPath => ({ drvPath, outputs: ['out'] }));
  const plan = { groups: [], requests: [{ roots }, { roots: [{ drvPath: 'pkg-137', outputs: ['dev'] }] }] };
  const cachedPaths = Object.values(graph).map(node => node.outputs.out);
  const records = extra => normalizeManifest({ graph, plan, cachedPaths: [...cachedPaths, ...extra] }, { now: 1 });
  const hit = publish(store, 1, records(['dev-137']));
  const partial = publish(store, 2, [...records([]),
    { kind: 'activity_snapshot', activityType: 'download', drvPath: 'pkg-137', status: 'cached', durationSeconds: 2 },
  ]);
  const { query, idle } = explorer(store);
  await query(partial, { packages: '' });
  await idle();
  const list = await query(partial, { packages: '', status: 'uncached' });
  assert.deepEqual(list.items.map(item => item.drvPath), ['pkg-137']);
  assert.equal(list.items[0].status, 'downloaded');
  assert.equal((await query(partial, { packages: '', status: 'cached' })).matched, 144);
  const detail = await query(partial, { package: 'pkg-137', baseline: hit.id });
  assert.deepEqual(detail.package.missingOutputs, ['dev-137']);
  assert.equal(detail.package.uncachedAtPlanning, true);
  assert.equal(detail.baseline.package.cachedAtPlanning, true);
  assert.deepEqual(detail.baseline.package.missingOutputs, []);
  assert.equal(store.db.prepare('SELECT count(DISTINCT id) AS n FROM package_index_pages').get().n, 1);
  // Old reporter streams lack labels. Only the saved copy of the exact plan
  // can fill in the per-output availability without replacing live outcomes.
  const saved = records([]);
  const live = registration(3);
  Object.assign(live.job, { kind: 'planner', planId: saved[0].entityId, checkRunId: 'planner' });
  const old = store.run(store.register(live).runKey);
  store.append({ invocationId: live.invocationId, streamId: 'planner', events: events([
    ...saved.map(({ labels, ...event }) => event),
    { kind: 'invocation_finish', terminal: true, status: 'success' },
  ]) });
  const archive = { ...live, invocationId: 'archive' };
  assert.equal((await query(old, { package: 'pkg-137' })).package.uncachedAtPlanning, false);
  store.saveArtifact(old.id, 1, [{ registration: archive, events: events(saved) }]);
  assert.equal((await query(old, { package: 'pkg-137' })).package.uncachedAtPlanning, true);
});

test('worker plans cannot hide planner attributes or an uncached root', async t => {
  const store = new EventStore(':memory:', { now });
  t.after(() => store.close());
  const { query, idle } = explorer(store);
  const root = pkg('root', 'tool', ['sets.linux.tool']);
  const workerRoot = { ...root, attributes: [] };
  const padding = Array.from({ length: 100 }, (_, i) => pkg('dep' + i));
  for (const [id, packPlanner, packWorker] of [[1, true, false], [2, false, true], [3, true, true], [4, false, false]]) {
    const worker = { kind: 'plan', derivations: [workerRoot, ...(packWorker ? padding : [])] };
    const planner = { kind: 'plan', derivations: [root, ...(packPlanner ? padding : [])],
      labels: { rootCache: '0' + (packPlanner ? ','.repeat(padding.length) : '') } };
    const run = publish(store, id, [
      ...(packWorker ? [worker, planner] : [planner, worker]),
      { kind: 'activity_snapshot', activityType: 'build', drvPath: root.drvPath, status: 'built', durationSeconds: 259 },
    ]);
    const params = { packages: '', status: 'uncached' };
    await query(run, params);
    await idle();
    const result = await query(run, params);
    assert.equal(result.matched, 1);
    assert.deepEqual(result.items[0].attributes, root.attributes);
    assert.equal(result.items[0].status, 'built');
    assert.deepEqual((await query(run, { package: root.drvPath })).package.missingOutputs, root.outputs);
  }
});
