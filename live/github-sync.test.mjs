import assert from 'node:assert/strict';
import test from 'node:test';
import { EventStore } from './store.mjs';
import { GithubSync } from './github-sync.mjs';
import { startGithubReconciler } from './github-reconcile.mjs';

const time = Date.parse('2026-11-30T12:00:00Z');
const delivery = (id, guid, status_code = 503) => ({ id, guid, status_code, delivered_at: new Date(time - id * 1000).toISOString() });

function fixture(t) {
  const store = new EventStore(':memory:');
  t.after(() => store.close());
  const state = { now: time, posts: [], pages: [] };
  const sync = new GithubSync(store.db, () => state.now);
  const app = {
    appJwt: () => 'app-jwt',
    request: async (path, token, options) => {
      assert.equal(token, 'app-jwt');
      if (options.method === 'POST') {
        state.posts.push(path);
        if (state.reject === path) throw new Error('Rejected');
        return null;
      }
      const url = new URL(path, 'https://api.github.com');
      assert.equal(url.pathname, '/app/hook/deliveries');
      const index = Number(url.searchParams.get('cursor') || '0');
      const headers = new Headers();
      if (index + 1 < state.pages.length)
        headers.set('link', '<https://api.github.com/app/hook/deliveries?cursor=' + (index + 1) + '>; rel="next"');
      options.onHeaders(headers);
      return state.pages[index];
    },
  };
  return { app, state, sync, store };
}

test('delivery retries group by GUID across pages and require a successful response before recovery', async t => {
  const { app, state, sync, store } = fixture(t);
  state.pages = [[delivery(10, 'recovered', 200), delivery(12, 'failed')], [delivery(13, 'failed'), delivery(14, 'recovered')]];
  await sync.deliveries(app);
  const health = sync.health([]).deliveries;
  assert.equal(health.failed, 2);
  assert.equal(health.recovered, 1);
  assert.equal(health.outstanding, 1);
  assert.deepEqual(state.posts, ['/app/hook/deliveries/12/attempts']);
  const restarted = new GithubSync(store.db, () => state.now);
  await restarted.deliveries(app);
  assert.equal(state.posts.length, 1);
  state.now += 121_000;
  await restarted.deliveries(app);
  assert.equal(state.posts.length, 2);
  state.pages = [[delivery(9, 'failed', 201)]];
  await restarted.deliveries(app);
  assert.equal(restarted.health([]).deliveries.recovered, 2);
  state.now += 4 * 86400_000;
  await restarted.deliveries(app);
  assert.equal(restarted.health([]).deliveries.failed, 0);
});

test('a rejected request backs off without blocking the next failed delivery', async t => {
  const { app, state, sync } = fixture(t);
  state.reject = '/app/hook/deliveries/1/attempts';
  state.pages = [[delivery(1, 'missing'), delivery(2, 'other')]];
  await assert.rejects(sync.deliveries(app), /redelivery unavailable/);
  await sync.deliveries(app);
  assert.deepEqual(state.posts, [state.reject, '/app/hook/deliveries/2/attempts']);
  assert.equal(sync.health([]).deliveries.outstanding, 2);
});

test('incomplete delivery scans keep their checkpoint and retries are bounded', async t => {
  const { app, state, sync } = fixture(t);
  state.pages = [[delivery(1, 'broken')], null];
  await assert.rejects(sync.deliveries(app));
  assert.equal(sync.health([]).deliveries.lastSuccess, null);
  assert.equal(state.posts.length, 0);
  state.pages.pop();
  for (let i = 0; i < 7; i++) {
    await sync.deliveries(app);
    state.now += 60 * 60_000;
  }
  assert.equal(state.posts.length, 5);
  assert.equal(sync.health([]).deliveries.exhausted, 1);
  assert.equal(sync.health([]).deliveries.recovered, 0);
});

test('missed runs are paged across ticks and restarts, preserving progress after a page failure', async t => {
  const { store, sync, state } = fixture(t);
  const identity = { repository: 'team/alpha', repositoryId: '1' };
  const pages = [];
  const warnings = [];
  const scope = 'repo:1';
  sync.success(scope, time - 3600_000);
  async function tick(fail) {
    const reader = new GithubSync(store.db, () => state.now);
    const stop = startGithubReconciler({
      store, sync: reader, now: () => state.now, listRepositories: () => [identity], token: 'test',
      onWarning: message => warnings.push(message),
      fetchImpl: async url => {
        const parsed = new URL(url);
        if (!parsed.pathname.endsWith('/actions/runs')) return new Response(null, { status: 404 });
        const page = Number(parsed.searchParams.get('page') || 1);
        pages.push(page);
        if (page === fail) return new Response(null, { status: 503 });
        const runs = Array.from({ length: page === 6 ? 2 : 30 }, (_, i) => ({
          id: 1000 - ((page - 1) * 30 + i), name: 'Build', run_attempt: 1, status: 'queued',
          head_sha: 'a'.repeat(40), created_at: new Date(time - 30_000).toISOString(),
          repository: { id: 1, full_name: identity.repository },
        }));
        return Response.json({ workflow_runs: runs });
      },
    });
    await new Promise(resolve => setImmediate(resolve));
    await stop();
    state.now += 60_000;
  }
  await tick(2);
  assert.deepEqual(pages, [1, 2]);
  assert.equal(sync.progress(scope).failed, time);
  assert.equal(sync.progress(scope).succeeded, time - 3600_000);
  await tick();
  assert.deepEqual(pages, [1, 2, 2, 3, 4, 5]);
  assert.equal(sync.progress(scope).next_page, 6);
  await tick();
  assert.equal(store.listRuns().length, 152);
  assert.equal(sync.progress(scope).succeeded, time);
  assert.equal(sync.progress(scope).failed, null);
  assert.equal(sync.progress(scope).next_page, null);
  assert.equal(sync.health([identity]).repositories[0].discovered, 152);
  assert.ok(warnings.some(w => w.includes('run discovery')));
});
