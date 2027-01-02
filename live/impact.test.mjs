import assert from 'node:assert/strict';
import test from 'node:test';
import { pathToFileURL } from 'node:url';
import { impactCheck } from './impact.mjs';
import { normalizeManifest } from './normalize.mjs';
import { Packages } from './packages.mjs';
import { runPath } from './run-links.mjs';
import { startCollector } from './server.mjs';
import { EventStore } from './store.mjs';

function setup(t, existing) {
  const now = () => 100000;
  const store = existing || new EventStore(':memory:', { now });
  if (!existing) t.after(() => store.close());
  const packages = new Packages(store, { now, signal: new AbortController().signal });

  function plan(id, requests, { edges = {}, cachedPaths = [], metadata = {} } = {}) {
    const invocationId = 'plan-' + id;
    const { runKey } = store.register({ invocationId,
      run: { repository: 'example/packages', repositoryId: '42', runId: String(id), workflow: 'Build',
        startedAtMs: 1000 * id, runAttempt: 1, ...metadata }, job: { jobId: 'plan', kind: 'planner', startedAtMs: id * 1000 } });
    const sets = new Map();
    const attributes = [];
    const graph = {};
    for (const [set, attr, drvPath, outputs = ['out']] of requests) {
      if (!sets.has(set)) sets.set(set, { id: set, roots: [] });
      sets.get(set).roots.push({ drvPath, outputs });
      attributes.push({ set, attr, drvPath });
      graph[drvPath] = { system: 'x86_64-linux', name: 'same-name', outputs: { out: drvPath + '/out', dev: drvPath + '/dev' } };
    }
    for (const [path, deps] of Object.entries(edges)) {
      (graph[path] ??= {}).inputDrvs = Object.fromEntries(deps.map(dep => [dep, ['out']]));
    }
    const events = normalizeManifest({ plan: { groups: [], requests: [...sets.values()] }, attributes, graph,
      ...(cachedPaths === null ? {} : { cachedPaths }) }, { now: now() });
    events.push({ occurredAtMs: now(), kind: 'invocation_finish', terminal: true, status: 'success' });
    store.append({ invocationId, streamId: 'plan', events: events.map((event, i) => ({ ...event, sequence: i + 1 })) });
    return store.run(runKey);
  }

  async function impact(run, baseline, options = {}) {
    const params = new URLSearchParams({ impact: '', ...(baseline && { baseline: baseline.id }), ...options });
    const query = () => packages.query(run, params, new Set(['42']));
    const first = await query();
    if (!first.pending) return first;
    await packages.index.queue;
    return query();
  }

  return { plan, impact };
}

test('a flake selecting one derivation has an empty attribute and a stable set key', async t => {
  const { plan, impact } = setup(t);
  const base = plan(1, [['checks.linux.first', '', 'old'], ['checks.linux.second', '', 'other']]);
  const head = plan(2, [['checks.linux.first', '', 'new'], ['checks.linux.second', '', 'other']]);
  const report = await impact(head, base);
  assert.equal(report.complete, true);
  assert.equal(report.summary.total, 2);
  assert.equal(report.summary.changed, 1);
  assert.equal(report.items[0].set, 'checks.linux.first');
  assert.equal(report.items[0].attr, '');
});

test('impact counts moved aliases once per current root across package sets and measures recorded fan-out', async t => {
  const { plan, impact } = setup(t);
  const base = plan(1, [
    ['linux', 'tool', 'a'], ['darwin', 'tool', 'b'], ['linux', 'oldAlias', 'a'],
    ['linux', 'lib', 'old-lib'], ['linux', 'libAlias', 'old-lib'],
    ['linux', 'app', 'old-app'], ['darwin', 'dropped', 'dropped'],
  ]);
  const head = plan(2, [
    ['linux', 'tool', 'a'], ['darwin', 'tool', 'b'],
    ['linux', 'lib', 'lib'], ['linux', 'libAlias', 'lib'],
    ['linux', 'app', 'app'], ['linux', 'newAlias', 'a'], ['linux', '@untrusted', 'new'],
  ], { cachedPaths: ['a/out', 'b/out', 'app/out'],
    edges: { app: ['via1', 'via2'], via1: ['lib'], via2: ['lib'] } });
  const report = await impact(head, base);
  assert.equal(report.complete, true);
  assert.deepEqual(report.summary, {
    total: 5, changed: 2, unchanged: 2, added: 1, removed: 1,
    cached: 1, uncached: 1, unknown: 0, addedCache: { cached: 0, uncached: 1, unknown: 0 },
    sets: 2, affectedSets: 2, downstream: 1, unknownSelections: 0,
    attributes: { changed: 3, added: 2, removed: 2, unchanged: 2 },
  });
  assert.equal(report.matched, 7);
  assert.deepEqual(report.items[0], { attr: 'lib', set: 'linux', status: 'changed', cache: 'uncached',
    before: 'old-lib', after: 'lib', consumers: 2 });
  const brief = await impact(head, base, { brief: '' });
  assert.deepEqual(brief.items, []);
  assert.deepEqual(brief.summary, report.summary);
  const check = impactCheck(brief);
  assert.match(check.title, /2 changed/);
  assert.match(check.title, /1 uncached/);
  assert.match(check.summary, /Changed \| 1 \| 1 \| 0/);
  assert.doesNotMatch(check.summary, /@untrusted/);
  const page = await impact(head, base, { status: 'changed', cache: 'uncached', q: 'OLD-LIB', offset: 1, limit: 1 });
  assert.equal(page.matched, 2);
  assert.equal(page.items[0].attr, 'libAlias');
  assert.deepEqual(page.summary, report.summary);
  const removed = await impact(head, base, { status: 'removed', q: 'darwin' });
  assert.deepEqual(removed.items.map(({ before, after, cache }) => [before, after, cache]), [['dropped', null, null]]);
});

test('split and merged aliases are attributed to their actual paths, even if the destination was already present', async t => {
  const { plan, impact } = setup(t);
  const base = plan(1, [['s', 'a', 'left'], ['s', 'b', 'left'], ['s', 'c', 'right'], ['s', 'd', 'other']]);
  const head = plan(2, [['s', 'a', 'left'], ['s', 'b', 'new'], ['s', 'c', 'right'], ['s', 'd', 'right']]);
  const report = await impact(head, base);
  assert.equal(report.summary.changed, 2);
  assert.equal(report.summary.unchanged, 1);
  assert.equal(report.summary.removed, 0);
  assert.equal(report.summary.added, 0);
  assert.deepEqual(report.items.map(({ attr, before, after }) => [attr, before, after]),
    [['b', 'left', 'new'], ['d', 'other', 'right']]);
});

test('requested output sets are order-independent and need all selected outputs cached', async t => {
  const { plan, impact } = setup(t);
  const base = plan(1, [['s', 'one', 'x', ['out']], ['s', 'two', 'y', ['out', 'dev']]]);
  const attrs = [['s', 'one', 'x', ['out', 'dev']], ['s', 'two', 'y', ['dev', 'out']]];
  const head = plan(2, attrs, { cachedPaths: ['x/out', 'y/out', 'y/dev'] });
  const report = await impact(head, base);
  assert.equal(report.summary.changed, 1);
  assert.equal(report.summary.uncached, 1);
  assert.equal(report.items[0].before, report.items[0].after);
  assert.equal(report.items[0].selectorChanges, '+dev');
  const unknown = await impact(plan(3, attrs, { cachedPaths: null }), base);
  assert.equal(unknown.summary.unknown, 1);
  assert.equal(unknown.summary.uncached, 0);
});

test('older, ambiguous or missing identities do not fabricate changes or generate a check', async t => {
  const { plan, impact } = setup(t);
  const base = plan(1, [['s', 'tool', 'base']]);
  const legacy = plan(2, [[undefined, 'tool', 'base']]);
  const ambiguous = plan(3, [['s', 'tool', 'a'], ['s', 'tool', 'b']]);
  const partial = plan(4, [['s', undefined, 'missing']]);
  assert.equal((await impact(legacy, base)).same, 1);
  for (const [head, baseline] of [[legacy, base], [ambiguous, base], [partial, base], [legacy, null]]) {
    const report = await impact(head, baseline);
    assert.equal(report.complete, false);
    assert.ok(report.warning);
    assert.equal(report.summary, undefined);
    assert.equal(impactCheck(report), null);
  }
});

test('impact rejects unbounded pages, malformed filters and unauthorized baseline runs', async t => {
  const { plan, impact } = setup(t);
  const attrs = [['s', 'tool', 'base']];
  const base = plan(1, attrs);
  const hidden = plan(2, attrs, { metadata: { repositoryId: '7', repository: 'other/private' } });
  const other = plan(3, attrs, { metadata: { workflow: 'Other' } });
  const head = plan(4, attrs);
  for (const options of [{ offset: -1 }, { limit: 101 }, { status: 'bad' }, { q: 'x'.repeat(2049) }])
    await assert.rejects(impact(head, base, options), { status: 400 });
  for (const baseline of [hidden, other, head]) await assert.rejects(impact(head, baseline), { status: 404 });
  await assert.rejects(impact(hidden, base), { status: 404 });
});

test('impact links from the PR summary preserve filters across package inspection and reload', {
  skip: process.env.NIX_LIVE_BROWSER_TESTS !== '1', timeout: 45000,
}, async t => {
  const { chromium } = await import(process.env.PLAYWRIGHT_MODULE
    ? pathToFileURL(process.env.PLAYWRIGHT_MODULE).href : 'playwright');
  const collector = await startCollector({ databasePath: ':memory:', grpcPort: 0, httpPort: 0, now: () => 100000,
    auth: { mode: 'oidc', audience: 'test', repositories: ['example/packages'] } });
  t.after(() => collector.close());
  const { plan } = setup(t, collector.store);
  const base = plan(1, [['linux', 'tool', 'old'], ['darwin', 'tool', 'other']], {
    metadata: { headSha: 'a'.repeat(40), branch: 'master' },
  });
  const head = plan(2, [['linux', 'tool', 'new'], ['darwin', 'tool', 'replacement']], {
    cachedPaths: ['replacement/out'],
    metadata: { baseSha: base.headSha, headSha: 'b'.repeat(40), branch: 'feature', pullRequestNumber: 4 },
  });
  const browser = await chromium.launch({ headless: true });
  t.after(() => browser.close());
  const page = await browser.newPage({ viewport: { width: 1120, height: 850 } });
  page.setDefaultTimeout(8000);
  await page.goto(collector.httpAddress + runPath(head.id));
  await page.getByRole('button', { name: /Package impact.*2 changed.*1 uncached.*PR base/ }).click();
  await page.getByLabel('Search impact').fill('linux');
  await page.getByRole('button', { name: /tool linux Changed/ }).click();
  await page.getByRole('region', { name: 'Package details' }).waitFor();
  const query = new URL(page.url()).searchParams;
  assert.equal(query.get('baseline'), base.id);
  assert.equal(query.get('package'), 'new');
  assert.equal(query.has('impactQ'), false);
  await page.goBack();
  await page.reload();
  await page.setViewportSize({ width: 390, height: 850 });
  await page.getByRole('button', { name: /tool linux Changed/ }).waitFor();
  assert.equal(await page.getByLabel('Search impact').inputValue(), 'linux');
  assert.equal(await page.locator('button.impact-row').count(), 1);
  assert.equal(await page.locator('.impact').evaluate(el => el.scrollWidth > el.clientWidth), false);
});
