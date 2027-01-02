import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { zstdCompressSync } from 'node:zlib';
import { compactLegacy } from './evidence.mjs';
import { graphStorageFromEnv, offloadBlock, readBlock } from './graph-storage.mjs';
import { sharedPlanId } from './normalize.mjs';
import { projectRun, projectRuns } from './project.mjs';
import { startCollector } from './server.mjs';
import { canonical, EventStore, runKey } from './store.mjs';

const run = { repository: 'org/repo', repositoryId: '123', runId: '42', runAttempt: 1 };
const key = runKey(run);
const registration = { invocationId: 'live', run, job: { jobId: 'plan', kind: 'planner', checkRunId: '44' } };
const derivations = Array.from({ length: 128 }, (_, i) => ({
  drvPath: '/nix/store/' + i + '.drv', dependencies: ['lib.drv'], outputs: ['out-' + i],
}));
const events = [
  { sequence: 1, kind: 'invocation_start', occurredAtMs: 1000 },
  { sequence: 2, kind: 'plan_summary', occurredAtMs: 2000, current: 128, total: 128 },
  { sequence: 3, kind: 'plan', occurredAtMs: 2000, derivations },
  { sequence: 4, kind: 'invocation_finish', occurredAtMs: 3000, status: 'success', terminal: true },
];
const archive = [{ registration: { ...registration, invocationId: 'archive' }, events }];
const batch = (items = events) => ({ invocationId: 'live', streamId: 's', events: items });
const signal = new AbortController().signal;
function directory(t) {
  const dir = mkdtempSync(join(tmpdir(), 'live-evidence-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}
function fixture(t) {
  const store = new EventStore(':memory:');
  t.after(() => store.close());
  store.register(registration);
  return store;
}

test('large plan identity matches canonical JSON including numeric keys, nested arrays and Unicode', () => {
  const graph = Object.fromEntries(Array.from({ length: 2000 }, (_, i) => ['é/' + i, { z: [false, null], a: i }]));
  const manifest = { version: 1, plan: { requests: [], groups: [] }, graph, attributes: [null, 'é'], extra: { 12: 'a', 3: 'b' } };
  assert.equal(sharedPlanId(manifest), 'plan-' + createHash('md5').update(JSON.stringify(canonical(manifest))).digest('hex'));
});

test('live, plan and combined reports share blocks without changing the stream cursor', async t => {
  const store = fixture(t);
  store.append(batch(events.slice(0, 2)));
  for (const id of [10, 11]) store.saveArtifact(key, id, archive);
  const fallback = projectRun(store, key);
  assert.equal(fallback.jobs[0].source, 'artifact');
  assert.equal(fallback.derivationBlocks.length, 1);
  const [block] = fallback.derivationBlocks;
  assert.deepEqual(JSON.parse(await readBlock(store.db, null, block.id, signal)), derivations);
  assert.equal(store.append(batch()).lastSequence, 4);
  assert.equal(store.append(batch()).changed, false);
  assert.equal(store.db.prepare('SELECT count(*) AS n FROM graph_blocks').get().n, 1);
  assert.equal(store.db.prepare('SELECT count(*) AS n FROM artifact_timelines').get().n, 1);
  assert.throws(() => store.append(batch([{ ...events[2], derivations: derivations.slice(1) }])), /Conflicting duplicate/);
  assert.throws(() => store.append(batch([{ ...events[2], sequence: 5, derivations: derivations.slice(1) },
    { ...events[3], sequence: 7 }])), /sequence gap/);
  assert.equal(store.db.prepare('SELECT count(*) AS n FROM graph_blocks').get().n, 1);
  store.artifactEvents = () => assert.fail('read a superseded fallback');
  const detail = projectRun(store, key);
  assert.equal(detail.jobs[0].source, 'live');
  assert.deepEqual(detail.derivationBlocks, [block]);
  assert.deepEqual(detail.run.planSummary, { cached: 128, total: 128 });
  assert.ok(!JSON.stringify(detail).includes(derivations[0].drvPath));
});

test('artifact-only run lists never load full timelines or dictionaries', t => {
  const store = fixture(t);
  store.saveArtifact(key, 11, archive);
  const expected = projectRun(store, key).run;
  store.artifactEvents = () => assert.fail('summary loaded a timeline');
  assert.deepEqual(projectRuns(store).runs[0], expected);
});

test('completed summaries respect the allowed run IDs and are evicted on late evidence', t => {
  const store = fixture(t);
  const other = { ...run, repository: 'org/other', repositoryId: '124' };
  const complete = meta => ({ run: { status: 'completed', conclusion: 'success' }, metadata: meta, jobs: [] });
  store.updateGithub(key, complete(run));
  store.updateGithub(runKey(other), complete(other));
  const all = projectRuns(store).runs;
  const filtered = Object.assign(Object.create(store), { runIds: () => [key] });
  assert.equal(all.length, 2);
  assert.deepEqual(projectRuns(filtered).runs, all.filter(record => record.id === key));
  const single = () => projectRuns(filtered).runs[0];
  assert.equal(single().telemetryStatus, 'incomplete');
  store.saveArtifact(key, 'late', archive);
  assert.deepEqual(single().planSummary, { cached: 128, total: 128 });
  store.append(batch([events[0], { ...events[3], sequence: 2, status: 'failed' }]));
  assert.equal(single().reportedStatus, 'failed');
  assert.equal(single().planSummary, null);
  assert.equal(projectRuns(store).runs.find(record => record.id === runKey(other)), all.find(record => record.id === runKey(other)));
});

test('legacy compaction survives restart and retries with unchanged acknowledgements', async t => {
  const path = join(directory(t), 'old.sqlite');
  let store = new EventStore(path);
  try {
    store.register(registration);
    store.append(batch());
    const epoch = store.revision;
    store.db.prepare('UPDATE events SET event=? WHERE sequence=3').run(JSON.stringify(canonical(events[2])));
    store.db.exec('DELETE FROM graph_blocks');
    store.db.prepare('INSERT INTO artifact_reports VALUES (?,?,?)').run(key, '11', JSON.stringify(archive));
    assert.equal(store.append(batch()).changed, false);
    await compactLegacy(store, path, signal);
    // Simulate interruption after the rows committed but before the schema marker.
    store.db.exec("DELETE FROM metadata WHERE key = 'compact_evidence'");
    store.close();
    store = new EventStore(path);
    await compactLegacy(store, path, signal);
    assert.equal(store.revision, epoch);
    assert.deepEqual(store.append(batch()), { lastSequence: 4, changed: false, revision: epoch, runKey: key });
    assert.equal(store.db.prepare('SELECT count(*) AS n FROM graph_blocks').get().n, 1);
    const [block] = projectRun(store, key).derivationBlocks;
    assert.deepEqual(JSON.parse(await readBlock(store.db, null, block.id, signal)), derivations);
    assert.deepEqual(store.artifactReports(key)[0].events[2].derivationBlock, block);
  } finally { store.close(); }
});

test('cold reads require a block referenced by the requested run', async t => {
  const tokenFile = join(directory(t), 'token');
  writeFileSync(tokenFile, 'dev-' + 'a'.repeat(48), { mode: 0o600 });
  const server = await startCollector({ databasePath: ':memory:', httpPort: 0, grpcPort: 0,
    auth: { mode: 'dev', repositories: [run.repository], tokenFile } });
  t.after(() => server.close());
  const { store } = server;
  store.register(registration);
  store.append(batch());
  const other = store.register({ ...registration, invocationId: 'other', run: { ...run, runId: '43' } }).runKey;
  const url = id => server.httpAddress + '/api/runs/' + encodeURIComponent(id);
  const detail = await (await fetch(url(key))).json();
  const query = '?derivations=' + detail.derivationBlocks[0].id;
  assert.deepEqual(await (await fetch(url(key) + query)).json(), derivations);
  assert.equal((await fetch(url(other) + query)).status, 404);
  assert.equal((await fetch(url(key) + '?derivations=unknown')).status, 404);
});

test('conditional object writes verify the read-back before releasing local data', async t => {
  const store = fixture(t);
  store.append(batch());
  const [block] = projectRun(store, key).derivationBlocks;
  const env = { NIX_CI_LIVE_GRAPH_URL: 'https://test.example/private', NIX_CI_LIVE_GRAPH_ACCESS_KEY_ID: 'test',
    NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY: 'test-key' };
  assert.equal(graphStorageFromEnv({ AWS_ACCESS_KEY_ID: 'cache' }), null);
  assert.throws(() => graphStorageFromEnv({ ...env, NIX_CI_LIVE_GRAPH_URL: 'http://unsafe' }));
  assert.throws(() => graphStorageFromEnv({ ...env, NIX_CI_LIVE_GRAPH_SECRET_ACCESS_KEY: '' }));
  let uploaded, corrupt = true;
  const remote = graphStorageFromEnv(env, async request => {
    assert.equal(request.redirect, 'error');
    assert.ok(request.headers.get('authorization').startsWith('AWS4-HMAC-SHA256 '));
    assert.equal(request.url, env.NIX_CI_LIVE_GRAPH_URL + '/graphs/v1/' + block.id + '.json.zst');
    if (request.method === 'PUT') {
      assert.equal(request.headers.get('if-none-match'), '*');
      if (uploaded) return new Response(null, { status: 412 });
      uploaded = new Uint8Array(await request.arrayBuffer());
      return new Response(null);
    }
    return new Response(corrupt ? zstdCompressSync('[]') : uploaded);
  });
  const read = remote => readBlock(store.db, remote, block.id, signal);
  await assert.rejects(offloadBlock(store.db, remote, signal), /Invalid graph block/);
  assert.deepEqual(JSON.parse(await read(null)), derivations);
  corrupt = false;
  assert.equal(await offloadBlock(store.db, remote, signal), true);
  assert.equal(await offloadBlock(store.db, remote, signal), false);
  assert.deepEqual(JSON.parse(await read(remote)), derivations);
  await assert.rejects(read(null), /Missing graph storage/);
  await assert.rejects(read({ ...remote, namespace: 'another bucket' }), /Missing graph storage/);
  assert.equal(store.append(batch()).changed, false);
  assert.equal(projectRun(store, key).run.status, 'success');
});
