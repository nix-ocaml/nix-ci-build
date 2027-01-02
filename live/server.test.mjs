import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { get } from 'node:http';
import * as sqlite from 'node:sqlite';
import { startCollector } from './ci/collector.mjs';
import { canonical } from './github.mjs';
import { grpc, ReportingClient } from './protocol.mjs';

const repository = 'nix-ocaml/nix-ci-build';
const registration = {
  invocationId: 'invocation-a',
  run: { repository, repositoryId: '1', runId: '22', runAttempt: 1, title: '<script>untrusted</script>' },
  job: { jobId: 'a', checkRunId: '33' },
};
const start = { sequence: 1, occurredAtMs: 1000, kind: 'invocation_start' };
const finish = { sequence: 2, occurredAtMs: 2000, kind: 'invocation_finish', terminal: true, status: 'success', durationSeconds: 1 };
const batch = events => ({ invocationId: registration.invocationId, streamId: 'source', events });

function invoke(client, method, request, token) {
  const metadata = new grpc.Metadata();
  if (token) metadata.set('authorization', `Bearer ${token}`);
  return new Promise((resolve, reject) => client[method](request, metadata, { deadline: Date.now() + 5000 }, (error, result) => error ? reject(error) : resolve(result)));
}

function directory(t) {
  const path = mkdtempSync(join(tmpdir(), 'nix-live-server-'));
  t.after(() => rmSync(path, { recursive: true, force: true }));
  return path;
}

test('GitHub runs load directly at their repository path with the selected job and view', async t => {
  const path = directory(t);
  const tokenFile = join(path, 'token');
  writeFileSync(tokenFile, 'test-only-' + 'a'.repeat(48), { mode: 0o600 });
  writeFileSync(join(path, 'index.html'), 'dashboard');
  const collector = await startCollector({
    databasePath: ':memory:', staticDirectory: path, httpPort: 0, grpcPort: 0,
    auth: { mode: 'dev', repositories: [repository], tokenFile },
  });
  t.after(() => collector.close());
  const old = '/runs/github%3Anix-ocaml%2Fnix-overlays%3A53184131855%3A1?repository=nix-ocaml%2Fnix-overlays&job=worker%3A2&view=activity';
  const expected = '/nix-ocaml/nix-overlays/runs/53184131855/attempts/1?job=worker%3A2&view=activity';
  const response = await fetch(collector.httpAddress + old, { redirect: 'manual' });
  assert.equal(response.status, 404);
  assert.equal(response.headers.get('location'), null);
  const page = await fetch(collector.httpAddress + expected, { redirect: 'manual' });
  assert.equal(page.status, 200);
  assert.equal(await page.text(), 'dashboard');
  assert.equal((await fetch(collector.httpAddress + '/owner/project/runs/invalid/attempts/1')).status, 404);
});

test('gRPC ACKs are durable across restart and REST/SSE expose committed projections', async t => {
  const path = directory(t);
  const token = 'test-only-' + 'a'.repeat(48);
  const tokenFile = join(path, 'token');
  writeFileSync(tokenFile, token, { mode: 0o600 });
  const config = { databasePath: join(path, 'events.sqlite'), httpPort: 0, grpcPort: 0, auth: { mode: 'dev', repositories: [repository], tokenFile } };
  let collector = await startCollector(config);
  let client = new ReportingClient(collector.grpcAddress, grpc.credentials.createInsecure());
  const controller = new AbortController();
  t.after(async () => { controller.abort(); client.close(); await collector.close(); });
  await assert.rejects(invoke(client, 'registerInvocation', registration), error => error.code === grpc.status.UNAUTHENTICATED);
  const response = await fetch(`${collector.httpAddress}/api/events`, { signal: controller.signal });
  const reader = response.body.getReader();
  assert.match(new TextDecoder().decode((await reader.read()).value), /event: ready/);
  const registered = await invoke(client, 'registerInvocation', registration, token);
  assert.equal(registered.runKey, 'github:nix-ocaml/nix-ci-build:22:1');
  assert.equal(registered.reportUrl, `${collector.httpAddress}/nix-ocaml/nix-ci-build/runs/22/attempts/1`);
  const invalidation = new TextDecoder().decode((await reader.read()).value);
  assert.match(invalidation, /event: invalidate/);
  assert.match(invalidation, /github:nix-ocaml\/nix-ci-build:22:1/);
  assert.deepEqual(await invoke(client, 'publish', batch([start, finish]), token), { lastSequence: 2 });
  const detail = await (await fetch(`${collector.httpAddress}/api/runs/${encodeURIComponent(registered.runKey)}`)).json();
  assert.equal(detail.run.status, 'success');
  assert.equal(detail.run.title, '<script>untrusted</script>');
  assert.equal(detail.jobs[0].durationSeconds, 1);
  assert.equal(detail.run.workflowStatus, null);
  assert.equal((await fetch(`${collector.httpAddress}/api/runs`, { headers: { origin: 'https://hostile.example' } })).status, 403);
  const foreignHostStatus = await new Promise((resolve, reject) => get(`${collector.httpAddress}/api/runs`, { headers: { host: 'hostile.example' } }, response => { response.resume(); resolve(response.statusCode); }).on('error', reject));
  assert.equal(foreignHostStatus, 403);
  assert.equal((await fetch(`${collector.httpAddress}/api/runs`, { method: 'POST' })).status, 405);
  controller.abort();
  client.close();
  const oldPort = Number(collector.grpcAddress.split(':').at(-1));
  await collector.close();
  collector = await startCollector({ ...config, grpcPort: oldPort });
  client = new ReportingClient(collector.grpcAddress, grpc.credentials.createInsecure());
  const revision = () => {
    const db = new (sqlite.Database || sqlite.DatabaseSync)(config.databasePath, { readOnly: true });
    try { return db.prepare("SELECT value FROM metadata WHERE key='revision'").get().value; }
    finally { db.close(); }
  };
  const before = revision();
  await invoke(client, 'registerInvocation', registration, token);
  assert.equal((await invoke(client, 'publish', batch([start, finish]), token)).lastSequence, 2);
  assert.equal(revision(), before);
  await assert.rejects(invoke(client, 'publish', batch([{ ...finish, sequence: 4 }]), token), error => error.code === grpc.status.FAILED_PRECONDITION && error.metadata.get('last-sequence')[0] === '2');
  assert.equal((await (await fetch(`${collector.httpAddress}/api/runs`)).json()).runs.length, 1);
});

test('startup without an explicit authentication trust configuration fails closed', async () => {
  await assert.rejects(startCollector({ databasePath: ':memory:', httpPort: 0, grpcPort: 0, auth: { mode: 'oidc', repositories: [repository] } }), /AUDIENCE/);
  await assert.rejects(startCollector({ databasePath: ':memory:', httpPort: 0, grpcPort: 0, auth: { mode: 'oidc', audience: 'nix-ci-build', repositories: [] } }), /allowlist/);
});

test('legacy cursors survive upgrade, preserving explicit zeroes and atomic replays', async t => {
  const path = directory(t);
  const token = 'legacy-test-' + 'a'.repeat(48);
  const tokenFile = join(path, 'token');
  writeFileSync(tokenFile, token, { mode: 0o600 });
  const databasePath = join(path, 'events.sqlite');
  const db = new (sqlite.Database || sqlite.DatabaseSync)(databasePath);
  const key = 'github:nix-ocaml/nix-ci-build:22:1';
  const original = {
    ...start, elapsedSeconds: 0, current: 0, terminal: false, durationSeconds: 0.001,
    derivations: [{ drvPath: '/nix/store/test.drv', identities: [{ set: 'tools', attr: '' }] }],
  };
  const encode = value => JSON.stringify(canonical(value));
  try {
    db.exec(`
      CREATE TABLE invocations (id TEXT PRIMARY KEY, run_key TEXT, registration TEXT, registered_at INTEGER);
      CREATE TABLE streams (invocation_id TEXT, id TEXT, last_sequence INTEGER, PRIMARY KEY(invocation_id,id));
      CREATE TABLE events (id INTEGER PRIMARY KEY, invocation_id TEXT, stream_id TEXT, sequence INTEGER,
        received_at INTEGER, event TEXT, UNIQUE(invocation_id,stream_id,sequence));
    `);
    db.prepare('INSERT INTO invocations VALUES (?,?,?,?)').run(registration.invocationId, key,
      encode({ ...registration, job: { ...registration.job, jobAttempt: 1 } }), 1000);
    db.prepare("INSERT INTO streams VALUES (?, 'source', 1)").run(registration.invocationId);
    db.prepare("INSERT INTO events VALUES (1, ?, 'source', 1, 1000, ?)").run(registration.invocationId, encode(original));
  } finally { db.close(); }
  const collector = await startCollector({ databasePath, auth: { mode: 'dev', repositories: [repository], tokenFile } });
  const client = new ReportingClient(collector.grpcAddress, grpc.credentials.createInsecure());
  t.after(async () => { client.close(); await collector.close(); });
  const publish = events => invoke(client, 'publish', batch(events), token);
  const registered = await invoke(client, 'registerInvocation', registration, token);
  assert.equal(registered.runKey, key);
  assert.equal((await publish([original])).lastSequence, 1);
  for (const [bad, code] of [
    [[finish, { ...finish, sequence: 4 }], grpc.status.FAILED_PRECONDITION],
    [[finish, { ...original, current: 1 }], grpc.status.ALREADY_EXISTS],
  ]) {
    await assert.rejects(publish(bad), error => error.code === code && error.metadata.get('last-sequence')[0] === '1');
    assert.equal((await publish([original])).lastSequence, 1);
  }
  await assert.rejects(publish([{ ...finish, labels: { x: 'a'.repeat(2049) } }]), { code: grpc.status.INVALID_ARGUMENT });
  await assert.rejects(publish([{ ...finish, elapsedSeconds: NaN }]), { code: grpc.status.INVALID_ARGUMENT });
  assert.equal((await publish([finish])).lastSequence, 2);
  await assert.rejects(invoke(client, 'registerInvocation', { ...registration, job: { jobId: 'b' } }, token),
    { code: grpc.status.ALREADY_EXISTS });
});

test('log rotation and gaps commit atomically with stream receipts', async t => {
  const path = directory(t);
  const token = 'test-' + 'c'.repeat(48);
  const tokenFile = join(path, 'token');
  writeFileSync(tokenFile, token, { mode: 0o600 });
  const collector = await startCollector({ databasePath: ':memory:', auth: { mode: 'dev', repositories: [repository], tokenFile } });
  const client = new ReportingClient(collector.grpcAddress, grpc.credentials.createInsecure());
  t.after(async () => { client.close(); await collector.close(); });
  const { runKey } = await invoke(client, 'registerInvocation', registration, token);
  const drvPath = '/nix/store/' + 'a'.repeat(32) + '-test.drv';
  const url = collector.httpAddress + '/api/runs/' + encodeURIComponent(runKey) + '?log=' + encodeURIComponent(drvPath);
  const page = async () => (await (await fetch(url)).json()).log;
  const chunk = (sequence, logOffset, bytes) => ({
    kind: 'log_chunk', occurredAtMs: 1000, sequence, logOffset, drvPath, logChunk: Buffer.from(bytes),
  });
  const publish = (...events) => invoke(client, 'publish', batch(events), token);
  const first = chunk(1, 0, [65, 226]);
  await assert.rejects(publish(first, chunk(2, 4, 'gap')), { code: grpc.status.INVALID_ARGUMENT });
  assert.equal(await page(), null);
  await publish(first);
  assert.equal((await page()).text, 'A');
  await publish(first, chunk(2, 2, [152, 131]));
  assert.equal((await page()).text, 'A☃');
  await publish(chunk(3, 0, 'new'));
  assert.equal((await page()).text, 'new');
  await assert.rejects(publish(chunk(3, 0, 'different')), { code: grpc.status.ALREADY_EXISTS });
  await assert.rejects(publish({ ...chunk(4, 0, []), logChunk: undefined }), { code: grpc.status.INVALID_ARGUMENT });
  assert.equal((await page()).text, 'new');
  await publish(chunk(4, 0, []));
  assert.equal(await page(), null);
});
