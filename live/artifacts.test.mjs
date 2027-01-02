import { test } from 'node:test';
import { stat } from 'node:fs/promises';
import { PassThrough } from 'node:stream';
import { readPlan } from './plan-import.mjs';
import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { zstdDecompressSync } from 'node:zlib';
import { ZipFile } from 'yazl';
import { importReport, matchJob, maxArchiveBytes, withDownloadedReport } from './artifacts.mjs';
import { normalizeGithub, startGithubReconciler } from './github-reconcile.mjs';
import { normalizeManifest, sharedPlanId } from './normalize.mjs';
import { packReports } from './evidence.mjs';
import { Packages } from './packages.mjs';
import { projectRun } from './project.mjs';
import { EventStore, normalizeEvent, runKey } from './store.mjs';

// These fixtures fit entirely inline. Larger plans include a separate
// block map which must be committed atomically with the report.
async function readSmallReport(...args) {
  const { reports, blocks } = await importReport(...args);
  assert.equal(blocks.size, 0);
  return reports;
}

const repo = { id: 42, full_name: 'org/repo' };
const run = {
  id: 9,
  run_attempt: 1,
  repository: repo,
  status: 'completed',
  conclusion: 'failure',
  run_started_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:50Z',
};
const start = Date.parse(run.run_started_at) / 1000;
const jobs = ['Plan package sets', 'Prerequisites / x, y', 'Packages / x', 'Packages / y'].map((label, i) => ({
  name: 'packages / linux / ' + label,
  id: i + 1,
  check_run_url: 'https://api.github.com/repos/org/repo/check-runs/' + (i + 10),
  status: 'completed',
  conclusion: i === 3 ? 'failure' : 'success',
  steps: [{ name: i ? 'Set up job' : 'Evaluate sets and validate ownership', number: 1 }],
}));
const gh = normalizeGithub(run, jobs);
const key = runKey(gh.metadata);
const identity = { runId: 'github:org/repo:9', attemptId: '1', repositoryId: '42' };
const manifest = {
  version: 1,
  plan: {
    groups: [
      { id: 'base', kind: 'shared', system: 'linux', consumers: ['x', 'y'], needs: [] },
      { id: 'x', kind: 'package', system: 'linux', consumers: ['x'], needs: ['base'] },
      { id: 'y', kind: 'package', system: 'linux', consumers: ['y'], needs: ['base'] },
    ],
    requests: [{ roots: [{ drvPath: 'a.drv', outputs: ['out'] }] }],
  },
  graph: { 'a.drv': { outputs: { out: 'a' } } },
  cachedPaths: ['a'],
};
const report = { startedAt: start + 1, finishedAt: start + 2, status: 'success' };

async function archive(overrides = {}, plan = manifest, folder = '') {
  const zip = new ZipFile();
  const files = {
    'plan/execution-plan.json': plan,
    'plan/planning.json': report,
    'plan/bootstrap.json': identity,
    'plan/workflow-job.json': { ...identity, checkRunId: '10' },
    'aggregate/index.html': '<script>ignored()</script>',
    'reports/base/logs/secret.log': 'do not import',
  };
  for (const [i, group] of plan.plan.groups.slice(0, 2).entries()) {
    const path = `reports/${group.id}/`;
    files[path + 'execution.json'] = { ...identity, ...report, groupId: group.id, planId: sharedPlanId(plan) };
    files[path + 'workflow-job.json'] = { ...identity, groupId: group.id, checkRunId: String(i + 11) };
    files[path + 'execution-events.jsonl'] = {
      type: 'phase_finish',
      status: 'success',
      groupId: group.id,
      time: start + 2,
      ...(i
        ? { phase: 'import_prerequisites', imported: ['bin', 'bash'] }
        : { phase: 'publish', published: ['bin'] }),
    };
  }
  for (const [path, data] of Object.entries({ ...files, ...overrides })) {
    if (path.startsWith(folder))
      zip.addBuffer(
        Buffer.from(typeof data === 'string' ? data : JSON.stringify(data)),
        path.slice(folder.length),
      );
  }
  zip.end();
  const bufs = [];
  for await (const chunk of zip.outputStream) bufs.push(chunk);
  return Buffer.concat(bufs);
}

test('a connected completed workflow imports only its combined report and preserves GitHub setup failures', async (t) => {
  const db = new EventStore(':memory:');
  t.after(() => db.close());
  const content = await archive();
  const name = 'nix-ci-abb64fb0-4239-4230-bb9b-abb64fb0eeee-report-1';
  const artifact = { id: 65, name, size_in_bytes: content.length, workflow_run: { id: 9, repository_id: 42 } };
  const artifacts = [
    { ...artifact, id: 2, expired: true },
    { ...artifact, id: 3, name: name.replace('-1', '-2') },
    { ...artifact, id: 4, workflow_run: { id: 8, repository_id: 42 } },
    { ...artifact, id: 5, size_in_bytes: maxArchiveBytes + 1 },
    { ...artifact, id: 6, name: 'tool' },
    artifact,
  ];
  let downloads = 0;
  const warnings = [];
  async function fetchImpl(url, options) {
    if (url === 'https://storage.example/zip') {
      assert.equal(options.headers, undefined);
      assert.equal(options.redirect, 'error');
      downloads++;
      return new Response(content);
    }
    assert.equal(options.headers.authorization, 'Bearer app-token');
    assert.ok(url.startsWith('https://api.github.com/repos/org/repo/actions/'));
    if (url.endsWith('/artifacts/65/zip')) {
      assert.equal(options.redirect, 'manual');
      return new Response(null, { status: 302, headers: { location: 'https://storage.example/zip' } });
    }
    if (url.includes('/artifacts?')) return Response.json({ artifacts, total_count: artifacts.length });
    if (url.includes('/jobs?')) return Response.json({ jobs });
    assert.ok(url.endsWith('/attempts/1'));
    return Response.json(run);
  }
  for (let pass = 0; pass < 2; pass++) {
    db.updateGithub(key, { ...gh, source: 'webhook' });
    const stop = startGithubReconciler({
      store: db,
      tokenProvider: async () => 'app-token',
      fetchImpl,
      onWarning: (msg) => warnings.push(msg),
    });
    try {
      for (let i = 0; i < 100 && (db.github(key).needsReconcile || db.github(key).reportState !== 'complete'); i++)
        await delay(10);
    } finally {
      await stop();
    }
    assert.deepEqual(warnings, []);
    assert.equal(db.github(key).reportState, 'complete');
    assert.equal(downloads, 1);
  }
  assert.equal(db.artifactReports(key).length, 3);
  assert.ok(!JSON.stringify(db.artifactReports(key)).includes('do not import'));
  const detail = projectRun(db, key);
  assert.equal(detail.run.durationSeconds, 50);
  assert.equal(detail.run.telemetryStatus, 'incomplete');
  assert.equal(detail.run.workflowStatus, 'failed');
  const missing = detail.jobs.find((job) => job.id === 'y');
  assert.equal(missing.githubStatus, 'failed');
  assert.equal(missing.status, 'incomplete');
  const consumer = detail.jobs.find((job) => job.id === 'x');
  assert.equal(consumer.metrics.imports, 2);
  assert.deepEqual(consumer.handoffs, [{ from: detail.jobs.find((j) => j.id === 'base').key, outputs: ['bin'] }]);
});

test('archive completes a broken stream without changing its cursor or duplicating a late terminal', async (t) => {
  const db = new EventStore(':memory:');
  t.after(() => db.close());
  db.updateGithub(key, gh);
  const reports = await readSmallReport(await archive(), gh.metadata, gh.jobs);
  const { registration, events } = reports[1];
  const live = { ...registration, invocationId: 'live' };
  db.register(live);
  const push = (events) => db.append({ invocationId: 'live', streamId: 'stream', events });
  push(events.slice(0, 1));
  const ended = projectRun(db, key, { now: Date.now() + 1e6 });
  assert.equal(ended.run.stale, false);
  assert.equal(ended.jobs.find((j) => j.key === 'live').status, 'incomplete');
  assert.ok(db.saveArtifact(key, 11, reports).changed);
  assert.equal(db.saveArtifact(key, 11, reports).changed, false);
  const job = () => projectRun(db, key).jobs.find((j) => j.key === 'live');
  assert.equal(job().source, 'artifact');
  assert.equal(job().status, 'success');
  assert.equal(db.events(key).length, 1);
  push(events);
  assert.equal(job().source, 'live');
  assert.equal(projectRun(db, key).jobs.length, 4);
  assert.equal(job().phases.length, 1);
});

test('a fully cached plan survives with no workers, while retries exclude older evidence', async (t) => {
  const db = new EventStore(':memory:');
  t.after(() => db.close());
  const zip = await archive({}, { ...manifest, plan: { ...manifest.plan, groups: [] } });
  db.updateGithub(key, gh);
  db.saveArtifact(key, 11, await readSmallReport(zip, gh.metadata, gh.jobs));
  const detail = projectRun(db, key);
  assert.deepEqual(detail.run.planSummary, { cached: 1, total: 1 });
  assert.equal(detail.jobs[0].metrics.cached, 1);
  assert.equal(detail.jobs.length, 1);
  assert.deepEqual(await readSmallReport(await archive(), { ...gh.metadata, runAttempt: 2 }, gh.jobs), []);
});

test('refreshing an older plan recovers identities once and leaves the workflow evidence intact', async t => {
  const now = () => gh.metadata.startedAtMs + 60000;
  const db = new EventStore(':memory:', { now });
  t.after(() => db.close());
  db.updateGithub(key, { ...gh, metadata: { ...gh.metadata, workflow: 'CI' }, reportState: 'complete' });
  const zip = await archive({}, { ...manifest, attributes: [{ set: 'test', attr: 'tool', drvPath: 'a.drv' }] });
  const old = await readSmallReport(zip, gh.metadata, gh.jobs);
  for (const event of old[0].events) {
    if (event.labels) delete event.labels.dictionaryVersion;
    for (const node of event.derivations || []) delete node.identities;
  }
  db.saveArtifact(key, 65, old);
  const packages = new Packages(db, { now, signal: new AbortController().signal });
  const query = () => packages.query(db.run(key), new URLSearchParams({ package: 'a.drv' }));
  assert.equal((await query()).package.identities, undefined);
  const before = projectRun(db, key).jobs;
  let downloads = 0;
  const fetchImpl = async url => {
    if (url.includes('/artifacts?')) return Response.json({ total_count: 1, artifacts: [
      { id: 65, name: 'nix-ci-abb64fb0-4239-4230-bb9b-abb64fb0eeee-report-1', size_in_bytes: zip.length },
    ] });
    if (url.endsWith('/artifacts/65/zip')) return new Response(null, { status: 302, headers: { location: 'https://storage.example/zip' } });
    if (url === 'https://storage.example/zip') { downloads++; return new Response(zip); }
    if (url.includes('/jobs?')) return Response.json({ jobs });
    return Response.json(run);
  };
  const start = () => startGithubReconciler({ store: db, now, fetchImpl, tokenProvider: async () => 'app-token' });
  const stop = start();
  try {
    for (let i = 0; i < 100 && !db.hasArtifact(key, '65:dictionary-v2'); i++) await delay(20);
    assert.equal((await query()).package.identities[0].set, 'test');
    assert.deepEqual(projectRun(db, key).jobs, before);
  } finally { await stop(); }
  const again = start();
  await delay(40);
  await again();
  assert.equal(downloads, 1);
});

test('reject unrelated or malformed evidence and ambiguous job names', async () => {
  const read = (data) => readSmallReport(data, gh.metadata, gh.jobs);
  await assert.rejects(read(await archive({ 'plan/bootstrap.json': { runId: 'wrong' } })), /Wrong run/);
  await assert.rejects(
    read(await archive({ 'reports/x/workflow-job.json': { ...identity, groupId: 'base' } })),
    /Wrong job/,
  );
  await assert.rejects(read(await archive({ 'reports/x/events.jsonl': 'not json' })), SyntaxError);
  await assert.rejects(read(Buffer.from('nope')));
  assert.equal(matchJob([gh.jobs[2], gh.jobs[2]], { name: 'Packages / x' }), undefined);
});

test('plan and worker artifacts fill the running matrix before the combined report', async (t) => {
  const db = new EventStore(':memory:');
  t.after(() => db.close());
  const running = normalizeGithub({ ...run, status: 'in_progress', conclusion: null }, jobs.slice(0, 2));
  db.updateGithub(key, running);
  const [planner] = await readSmallReport(await archive({}, manifest, 'plan/'), running.metadata, running.jobs, {
    kind: 'plan',
  });
  db.saveArtifact(key, 42, [planner]);
  assert.equal(projectRun(db, key).run.counts.planned, 3);
  const worker = await archive({}, manifest, 'reports/base/');
  const options = { kind: 'worker', planner: db.artifactReports(key, 42)[0], groupId: 'base' };
  const records = await readSmallReport(worker, running.metadata, running.jobs, options);
  db.saveArtifact(key, 43, records);
  assert.equal(projectRun(db, key).run.counts.planned, 2);
  assert.equal(projectRun(db, key).run.telemetryStatus, 'receiving');
  await assert.rejects(
    importReport(worker, running.metadata, running.jobs, { ...options, groupId: 'x' }),
    /Inconsistent/,
  );
  db.updateGithub(key, gh);
  db.saveArtifact(key, 44, await readSmallReport(await archive(), gh.metadata, gh.jobs));
  const detail = projectRun(db, key);
  assert.equal(detail.run.invocationCount, 3);
  assert.equal(detail.jobs.filter((job) => job.id === 'base').length, 1);
  assert.equal(detail.jobs.find((job) => job.id === 'base').metrics.published, 1);
});

function largePlan() {
  // Cross both chunk limits. Include numeric output names, mixed Unicode,
  // aliases and output selection so each affects identity or cache masks.
  const graph = { ...manifest.graph };
  for (let i = 0; i < 300; i++) {
    graph['/nix/store/' + i + '.drv'] = {
      name: 'café–' + i, system: 'linux', outputs: { out: 'default', 12: 'a', 3: 'b' },
      inputDrvs: { 'a.drv': ['out'], 'lib.drv': ['lib', 'dev'] },
      attrs: i > 150 ? ['αβ'.repeat(450), 'xyz'.repeat(300)] : [],
      env: { password: 'unrelated fixture data' },
    };
  }
  return {
    version: 1, graph, plan: {
      ...manifest.plan,
      requests: ['x', 'y'].map(id => ({ id, ...manifest.plan.requests[0] })),
    },
    cachedPaths: manifest.cachedPaths,
    attributes: [{ set: 'x', attr: '', drvPath: 'a.drv' }, { set: 'y', attr: 'alias', drvPath: 'a.drv' }],
    runners: { linux: 'ubuntu-latest' },
  };
}

test('Rust archive ingestion matches live plan identity, matrix, cache masks, timelines and graph blocks', async () => {
  for (const plan of [largePlan(), {
    ...manifest, graph: { 'a.drv': { outputs: { out: 'a' }, attrs: ['愛'.repeat(800), '愛'.repeat(800)] } },
  }]) {
    const { reports, blocks } = await importReport(await archive({}, plan, 'plan/'), gh.metadata, gh.jobs, { kind: 'plan' });
    const [actual] = reports;
    const now = report.finishedAt * 1000;
    const items = normalizeManifest(plan, { now }).map((event, i) => normalizeEvent({ ...event, sequence: i + 2 }));
    const expected = packReports([{
      ...actual,
      events: [actual.events[0], ...items, actual.events.at(-1)],
    }]);
    const packed = packReports(reports, blocks);
    assert.equal(actual.registration.job.planId, sharedPlanId(plan));
    assert.equal(packed.headers, expected.headers);
    assert.deepEqual(packed.timelines, expected.timelines);
    assert.deepEqual([...packed.blocks.keys()], [...expected.blocks.keys()]);
    for (const [id, compressed] of packed.blocks) {
      assert.ok(zstdDecompressSync(compressed).equals(zstdDecompressSync(expected.blocks.get(id))), 'block ' + id);
    }
  }
});

test('a combined archive can reuse only a matching planner and still checks job ownership', async t => {
  const db = new EventStore(':memory:');
  t.after(() => db.close());
  db.updateGithub(key, gh);
  const plan = largePlan();
  const first = await importReport(await archive({}, plan, 'plan/'), gh.metadata, gh.jobs, { kind: 'plan' });
  db.savePreparedArtifact(key, 'plan', packReports(first.reports, first.blocks));
  const [previous] = db.artifactReports(key, 'plan');
  assert.match(previous.planDigest, /^[a-f0-9]{64}$/);
  const read = data => importReport(data, gh.metadata, gh.jobs, { previous });
  const same = await archive({}, plan);
  const reused = await read(same);
  assert.equal(reused.blocks.size, 0);
  const full = await importReport(same, gh.metadata, gh.jobs);
  assert.ok(full.blocks.size > 0);
  assert.deepEqual(reused.reports, full.reports);
  const unrelated = structuredClone(previous);
  unrelated.registration.run.runAttempt++;
  assert.ok((await importReport(same, gh.metadata, gh.jobs, { previous: unrelated })).blocks.size > 0);
  const changed = await read(await archive({}, { ...plan, cachedPaths: [] }));
  assert.ok(changed.blocks.size > 0);
  assert.notEqual(changed.reports[0].registration.job.planId, previous.registration.job.planId);
  await assert.rejects(read(await archive({ 'plan/workflow-job.json': { ...identity, checkRunId: '999' } }, plan)),
    /Unrecognized job/);
});

test('a malformed plan never commits a partial batch or falls back to another parser', async () => {
  const plan = largePlan();
  // The importer can already have emitted compressed blocks when a late
  // derivation fails validation.
  plan.graph['bad.drv'] = { system: 'x'.repeat(129) };
  await assert.rejects(importReport(await archive({}, plan, 'plan/'), gh.metadata, gh.jobs, { kind: 'plan' }));
  for (const data of ['{}', '{"version":1,"graph":{},"graph":{},"plan":{"groups":[]}}', '{"graph":']) {
    const zip = await archive({ 'plan/execution-plan.json': data });
    await assert.rejects(importReport(zip, gh.metadata, gh.jobs));
  }
});

test('cancelling an incomplete manifest stops the importer and discards the private download', async () => {
  const controller = new AbortController();
  let path;
  const fetchImpl = async url => url === 'https://storage.example/zip'
    ? new Response('fixture')
    : new Response(null, { status: 302, headers: { location: 'https://storage.example/zip' } });
  const options = { id: 7, api: 'https://api.example', repository: 'org/repo', bearer: 'token',
    signal: controller.signal, fetchImpl };
  await assert.rejects(withDownloadedReport(options, async archive => {
    path = archive;
    assert.equal((await stat(path)).mode & 0o077, 0);
    const input = new PassThrough();
    const reading = readPlan(input, controller.signal);
    input.write('{"version":1,"graph":{');
    controller.abort();
    return reading;
  }), { name: 'AbortError' });
  await assert.rejects(stat(path), { code: 'ENOENT' });
});
