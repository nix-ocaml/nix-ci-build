import test from 'node:test';
import assert from 'node:assert/strict';
import { ImpactChecks } from './github-checks.mjs';
import { normalizeGithub } from './github-reconcile.mjs';
import { normalizeManifest } from './normalize.mjs';
import { Packages } from './packages.mjs';
import { ReportingService } from './protocol.mjs';
import { EventStore, normalizeEvent } from './store.mjs';

function fixture(t) {
  const controller = new AbortController();
  let clock = 60000;
  const now = () => clock;
  const store = new EventStore(':memory:', { now });
  t.after(() => { controller.abort(); store.close(); });
  const packages = new Packages(store, { signal: controller.signal, now });
  const repository = { full_name: 'test/packages', id: 808 };
  function add(id, pr = false) {
    const head = String(id).repeat(40);
    const snapshot = normalizeGithub({
      repository, head_repository: repository, id, run_attempt: 1, name: 'CI',
      event: pr ? 'pull_request' : 'push', status: 'completed', conclusion: 'success',
      run_started_at: new Date(id * 1000).toISOString(), head_sha: head, head_branch: pr ? 'feature' : 'main',
      pull_requests: pr ? [{ number: 23, head: { sha: head, repo: repository }, base: { ref: 'main', sha: '1'.repeat(40), repo: repository } }] : [],
    }, []);
    const run = snapshot.metadata;
    const drvPath = `/nix/store/${id}-example.drv`;
    const invocationId = 'planner-' + id;
    const { runKey } = store.register({ invocationId, run, job: { jobId: 'plan', kind: 'planner' } });
    const events = normalizeManifest({
      attributes: [{ set: 'a', attr: 'example', flake: 'https://hidden@example.com', drvPath },
        { set: 'a.example', attr: '', drvPath }],
      graph: { [drvPath]: { name: 'example', system: 'linux', inputDrvs: { input: ['dev'] }, outputs: { out: 'o', dev: 'd' } } },
      plan: { groups: [], requests: ['a', 'a.example'].map(id => ({ id, roots: [{ drvPath, outputs: ['out'] }] })) }, cachedPaths: ['o'],
    }).map((event, i) => ({ ...event, sequence: i+1 }));
    const { requestSerialize, requestDeserialize } = ReportingService.Publish;
    store.append(requestDeserialize(requestSerialize({ invocationId, streamId: 'planner', events })));
    store.updateGithub(runKey, snapshot);
    return { run: store.run(runKey), snapshot, drvPath };
  }
  const base = add(1);
  add(2);
  const current = add(3, true);
  const calls = [];
  const app = {
    config: { publicUrl: 'https://ci.example', appId: '52' },
    isRepositoryConnected: async () => true,
    installationToken: async (identity, permissions) => {
      assert.equal(identity.repositoryId, '808');
      assert.deepEqual(permissions, { checks: true });
      return 'scoped';
    },
    request: async (url, token, {method, body}) => {
      assert.equal(token, 'scoped');
      calls.push({ url, method, body });
      return { check_runs: [], total_count: 0 };
    },
  };
  const warnings = [];
  const checks = new ImpactChecks({ app, store, packages, now, signal: controller.signal,
    onWarning: warning => warnings.push(warning) });
  return { checks, app, calls, packages, warnings, base, ...current, advance: () => { clock += 30000; } };
}

test('protobuf preserves output selectors and identities without arbitrary flake URLs', async t => {
  const { run, packages, drvPath, base } = fixture(t);
  const result = await packages.query(run, new URLSearchParams({ package: drvPath, baseline: base.run.id }));
  assert.deepEqual(result.package.identities, [
    { set: 'a', attr: 'example', outputs: ['out'] },
    { set: 'a.example', attr: '', outputs: ['out'] },
  ]);
  assert.deepEqual(result.package.outputNames, ['out', 'dev']);
  assert.deepEqual(result.package.inputOutputs, [{ outputs: ['dev'] }]);
  assert.equal(result.baseline.match, 'identity');
  assert.doesNotMatch(JSON.stringify(result), /hidden/);
  for (const invalid of [{ outputNames: ['bad'] }, { inputOutputs: [{}] }, { identities: [{ attr: 'a' }] }]) {
    assert.throws(() => normalizeEvent({ kind: 'plan', sequence: 1, occurredAtMs: 1,
      derivations: [{ drvPath, ...invalid }] }));
  }
});

test('one neutral impact check for the verified PR commit prefers the exact base over a newer push', async t => {
  const { run, snapshot, calls, warnings, checks, base } = fixture(t);
  for (let i=0; i<2; i++) {
    checks.schedule(run, snapshot);
    checks.schedule(run, snapshot);
    await checks.idle();
  }
  assert.deepEqual(warnings, []);
  assert.equal(calls.length, 2);
  const { url, method, body } = calls[1];
  assert.equal(url, '/repos/test/packages/check-runs');
  assert.equal(method, 'POST');
  assert.equal(body.head_sha, snapshot.run.headSha);
  assert.equal(body.conclusion, 'neutral');
  assert.match(body.output.title, /^1 changed/);
  assert.match(body.output.summary, /PR base/);
  assert.equal(new URL(body.details_url).searchParams.get('baseline'), base.run.id);
});

test('check writes skip forks, unverified events, revoked access and already published checks', async t => {
  const { app, run, snapshot, checks, calls, advance } = fixture(t);
  for (const change of [
    { source: 'webhook' }, { run: { ...snapshot.run, headRepositoryId: '999' } },
    { metadata: { ...snapshot.metadata, headSha: 'b'.repeat(40) } },
    { metadata: { ...snapshot.metadata, repositoryId: '999' } },
  ]) {
    checks.schedule(run, { ...snapshot, ...change });
    await checks.idle();
  }
  app.isRepositoryConnected = async () => false;
  checks.schedule(run, snapshot);
  await checks.idle();
  assert.equal(calls.length, 0);
  app.isRepositoryConnected = async () => true;
  app.request = async (url, token, options) => {
    calls.push(options.method || 'GET');
    return { check_runs: [{ app: { id: 52 }, external_id: 'nix-ci-build:3:1' }] };
  };
  advance();
  checks.retry();
  await checks.idle();
  assert.deepEqual(calls, ['GET']);
});
