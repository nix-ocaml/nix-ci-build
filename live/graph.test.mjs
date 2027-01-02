import assert from 'node:assert/strict';
import test from 'node:test';
import { EventStore } from './store.mjs';
import { Packages } from './packages.mjs';
import { runPath } from './run-links.mjs';
import { startCollector } from './server.mjs';

const now = () => 100000;
const drv = (drvPath, dependencies = [], name = drvPath, extra = {}) => ({
  drvPath, dependencies, name, attributes: [name], system: 'x86_64-linux', ...extra,
});
const selected = (...outputs) => outputs.map(outputs => ({ outputs }));
const ids = items => items.map(item => item.drvPath);

function publish(store, id, derivations, run = {}) {
  const invocationId = 'plan-' + id;
  const { runKey } = store.register({ invocationId, job: { jobId: 'plan', kind: 'planner' },
    run: { repository: 'test/project', repositoryId: '1', workflow: 'CI', runId: String(id),
      runAttempt: 1, startedAtMs: id * 1000, ...run } });
  store.append({ invocationId, streamId: 'plan', events: [
    { sequence: 1, occurredAtMs: id * 1000, kind: 'plan', derivations },
    { sequence: 2, occurredAtMs: id * 1000 + 1, kind: 'invocation_finish', terminal: true, status: 'success' },
  ] });
  return store.run(runKey);
}

function setup(t) {
  const store = new EventStore(':memory:', { now });
  t.after(() => store.close());
  const service = new Packages(store, { now, signal: new AbortController().signal });
  const query = async (run, params) => {
    const ask = () => service.query(run, new URLSearchParams(params), new Set(['1']));
    const result = await ask();
    if (!result.pending) return result;
    await service.index.queue;
    return ask();
  };
  return { service, store, query };
}

test('shortest recorded paths in both directions are cycle safe and keep unindexed references explicit', async t => {
  const { store, query, service } = setup(t);
  const run = publish(store, 1, [
    drv('root', ['a', 'b', 'a', 'outside']), drv('a', ['next']), drv('next', ['leaf']),
    drv('b', ['leaf']), drv('leaf', ['root'], 'openssl'), drv('unrelated'),
  ]);
  const graph = 'root';
  const result = await query(run, { graph });
  assert.deepEqual(ids(result.items), ['a', 'b', 'outside']);
  assert.equal(result.items.at(-1).indexed, false);
  assert.equal(result.reachable, 4);
  assert.equal(result.roots, 4);
  assert.equal(result.missingEdges, 1);
  const search = await query(run, { graph, q: 'OPENSSL' });
  assert.deepEqual(ids(search.items), ['leaf']);
  assert.equal(search.items[0].distance, 2);
  assert.deepEqual(ids((await query(run, { graph, target: 'leaf' })).path), ['root', 'b', 'leaf']);
  const reverse = await query(run, { graph: 'leaf', direction: 'consumers', target: graph });
  assert.deepEqual(ids(reverse.path), ['leaf', 'b', 'root']);
  assert.equal(reverse.reachable, 4);
  for (const target of ['unrelated', 'absent'])
    assert.equal((await query(run, { graph, target })).disconnected, true);
  service.index.definition = () => { throw new Error('private block'); };
  const partial = await query(run, { graph });
  assert.equal(partial.unavailable, true);
  assert.deepEqual(ids(partial.items), ['a', 'b']);
  assert.equal((await query(run, { graph: 'a' })).unavailable, false);
});

function versions(v) {
  return [
    drv('root' + v, ['a' + v, 'b' + v, 'common', 'external' + v], 'root', {
      inputOutputs: selected(['out'], ['out'], [v === 1 ? 'out' : 'dev'], ['out']),
    }),
    drv('a' + v, ['leaf' + v], 'a'), drv('b' + v, ['leaf' + v], 'b'),
    drv('leaf' + v, ['common'], 'openssl-' + v, { identities: [{ set: 'linux', attr: 'openssl' }] }),
    drv('common'), drv('other', [], 'openssl-' + v, { identities: [{ set: 'musl', attr: 'openssl' }] }),
  ];
}

test('recursive diffs follow stable identities, preserve selector changes and show shared inputs once', async t => {
  const { store, query } = setup(t);
  const old = publish(store, 1, versions(1));
  const run = publish(store, 2, versions(2));
  const params = { graph: 'root2', direction: 'changes', baseline: old.id };
  const result = await query(run, params);
  assert.equal(result.truncated, false);
  assert.equal(result.compared, 4);
  assert.equal(result.shared, 1);
  assert.equal(result.unknownSelectors, 1);
  const changed = result.nodes.find(row => row.kind === 'local');
  assert.equal(changed.via, 'identity');
  assert.equal(changed.before.drvPath, 'leaf1');
  assert.equal(changed.after.drvPath, 'leaf2');
  assert.equal(result.nodes[changed.parent].after.drvPath, 'a2');
  const outputs = result.nodes.find(row => row.kind === 'outputs');
  assert.deepEqual(outputs.oldOutputs, ['out']);
  assert.deepEqual(outputs.outputs, ['dev']);
  assert.equal(result.nodes.find(row => row.kind === 'added').after.indexed, false);
  assert.equal(result.nodes.find(row => row.kind === 'removed').before.drvPath, 'external1');
  assert.equal((await query(run, { ...params, graph: 'common' })).reason, 'same');
});

test('an input removal is a graph change and reordered output selections are equivalent', async t => {
  const { store, query } = setup(t);
  const old = publish(store, 1, [drv('old', ['common', 'gone'], 'pkg', {
    inputOutputs: selected(['out', 'dev'], ['out']),
  })]);
  const run = publish(store, 2, [drv('new', ['common'], 'pkg', { inputOutputs: selected(['dev', 'out']) })]);
  const trace = await query(run, { graph: 'new', direction: 'changes', baseline: old.id });
  assert.deepEqual(trace.nodes.map(item => item.kind), ['changed', 'removed']);
  assert.equal(trace.nodes[1].before.drvPath, 'gone');
});

test('missing evidence and ambiguous node matches never manufacture a changed path', async t => {
  const { store, query, service } = setup(t);
  const old = publish(store, 1, [drv('old', ['a', 'b'], 'root'), drv('a', [], 'ambiguous'), drv('b', [], 'ambiguous')]);
  const run = publish(store, 2, [drv('new', ['c'], 'root'), drv('c', [], 'ambiguous')]);
  const params = { graph: 'new', direction: 'changes', baseline: old.id };
  const result = await query(run, params);
  assert.equal(result.compared, 1);
  assert.equal(result.nodes.find(row => row.kind === 'added').via, 'ambiguous');
  assert.equal((await query(run, { ...params, graph: 'c' })).reason, 'ambiguous');
  assert.equal((await query(run, { graph: 'absent' })).missing, true);
  assert.equal((await query(run, { graph: 'new', direction: 'changes' })).reason, 'noBaseline');
  service.index.definition = () => { throw new Error('private block'); };
  const unavailable = await query(run, params);
  assert.equal(unavailable.unavailable, true);
  assert.equal(unavailable.nodes[0].kind, 'missing');
  assert.ok(!JSON.stringify(unavailable).includes('private block'));
});

test('graph pages, paths, remote comparisons and baseline access are bounded', async t => {
  const { store, query, service } = setup(t);
  const chain = v => Array.from({ length: 80 }, (_, i) =>
    drv(v + i, i < 79 ? [v + (i + 1)] : [], 'lib-' + i));
  const other = publish(store, 1, chain('hidden'), { repositoryId: '2', repository: 'other/project' });
  const old = publish(store, 2, chain('old'));
  const run = publish(store, 3, chain('new'));
  const graph = 'new0';
  const page = await query(run, { graph, q: 'lib-' });
  assert.equal(page.matched, 79);
  assert.equal(page.items.length, page.limit);
  assert.equal((await query(run, { graph, q: 'lib-', offset: page.limit })).items[0].distance, page.limit + 1);
  const far = await query(run, { graph, target: 'new79' });
  assert.equal(far.path.length + far.skipped, 80);
  assert.ok(far.skipped > 0);
  assert.equal(far.hops, 79);
  assert.equal(far.path[0].drvPath, graph);
  let reads = 0;
  const definition = service.index.definition.bind(service.index);
  service.index.definition = (...args) => { reads++; return definition(...args); };
  const trace = await query(run, { graph, direction: 'changes', baseline: old.id });
  assert.equal(trace.truncated, true);
  assert.equal(trace.nodes.at(-1).kind, 'limit');
  assert.equal(reads, 48);
  for (const args of [{ offset: -1 }, { q: 'x'.repeat(2050) }, { direction: 'unknown' }])
    await assert.rejects(query(run, { graph, ...args }), { status: 400 });
  await assert.rejects(query(run, { graph, direction: 'changes', baseline: other.id }), { status: 404 });
  await assert.rejects(query(other, { graph }), { status: 404 });
});

test('graph inspector searches, follows an input, traverses consumers and traces a baseline',
  { skip: process.env.NIX_LIVE_BROWSER_TESTS !== '1' }, async t => {
    const { chromium } = await import('playwright');
    const collector = await startCollector({ databasePath: ':memory:', now, grpcPort: 0, httpPort: 0,
      auth: { mode: 'oidc', audience: 'test', repositories: ['test/project'] } });
    t.after(() => collector.close());
    publish(collector.store, 1, versions(1));
    const run = publish(collector.store, 2, versions(2));
    const browser = await chromium.launch();
    try {
      const page = await browser.newPage();
      page.setDefaultTimeout(15000);
      const params = new URLSearchParams({ view: 'packages', package: 'root2' });
      await page.goto(collector.httpAddress + runPath(run.id) + '?' + params);
      await page.getByRole('tab', { name: 'Graph', exact: true }).click();
      await page.getByLabel('Find a dependency path').fill('openssl');
      await page.getByRole('button', { name: /openssl-2.*2 hops/ }).click();
      await page.getByText('Shortest recorded path · 2 hops').waitFor();
      const target = new URL(page.url()).searchParams;
      assert.equal(target.get('graph'), 'inputs');
      assert.equal(target.get('target'), 'leaf2');
      await page.reload();
      await page.getByText('Shortest recorded path · 2 hops').waitFor();
      await page.getByRole('button', { name: 'Consumers', exact: true }).click();
      await page.getByText('No direct consumers recorded.').waitFor();
      await page.getByRole('button', { name: 'Trace changes' }).click();
      await page.setViewportSize({ width: 390, height: 844 });
      await page.getByText('Selected outputs changed').waitFor();
      await page.getByText('Matched by set and attribute').first().waitFor();
      assert.ok(await page.locator('.dep-graph').evaluate(element => element.scrollWidth <= element.clientWidth));
      assert.equal(new URL(page.url()).searchParams.has('target'), false);
      await page.getByRole('button', { name: 'Now leaf2' }).first().click();
      await page.getByRole('heading', { name: 'openssl-2' }).waitFor();
      assert.equal(new URL(page.url()).searchParams.has('graph'), false);
    } finally { await browser.close(); }
  });
