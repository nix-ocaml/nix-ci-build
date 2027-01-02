// This test client shares the real collector's offline network and PID
// namespaces. All requests go through its deployed HTTP and gRPC listeners.
import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { request } from 'node:http';
import { setTimeout as delay } from 'node:timers/promises';
import { grpc, ReportingClient } from '../protocol.mjs';

const origin = process.env.NIX_CI_LIVE_PUBLIC_URL;
const host = new URL(origin).host;
assert.equal(process.env.NIX_CI_LIVE_DB, '/data/events.sqlite');
assert.equal(process.env.NIX_CI_LIVE_BIND, '0.0.0.0');

function probe(path, headers = {}, body) {
  return new Promise((resolve, reject) => {
    const req = request({
      hostname: '127.0.0.1', port: 8799, path,
      method: body === undefined ? 'GET' : 'POST',
      headers: { host, ...headers }, timeout: 5000,
    }, response => {
      let data = '';
      response.setEncoding('utf8');
      response.on('data', chunk => { data += chunk; });
      response.on('error', reject);
      response.on('end', () => resolve({ status: response.statusCode, headers: response.headers, data }));
    });
    req.on('error', reject);
    req.on('timeout', () => req.destroy(new Error('Collector request timed out')));
    req.end(body);
  });
}

for (let attempt = 0; ; attempt++) {
  try {
    assert.equal((await probe('/healthz')).status, 200);
    break;
  } catch (error) {
    if (error.code !== 'ECONNREFUSED' || attempt >= 100) throw error;
    await delay(100);
  }
}

const status = await readFile('/proc/1/status', 'utf8');
assert.match(status, /^Name:\s+nix-ci-live$/m);
assert.match(status, /^Uid:\s+1000\s+1000\s+1000\s+1000$/m);
assert.match(status, /^Gid:\s+1000\s+1000\s+1000\s+1000$/m);
assert.match(status, /^NoNewPrivs:\s+1$/m);
assert.equal((await probe('/healthz', { host: 'localhost:8799' })).status, 403);
assert.match((await probe('/')).data, /Build Observatory/);
for (const path of ['/app.js', '/app.css']) {
  const asset = await probe(path);
  assert.equal(asset.status, 200);
  assert.ok(asset.data.length > 100);
}
assert.equal((await probe('/api/runs')).status, 401);
assert.equal((await probe('/api/admin/health')).status, 401);
assert.equal(JSON.parse((await probe('/api/session')).data).mode, 'github');
const login = await probe('/auth/github');
assert.equal(login.status, 303);
const redirect = new URL(login.headers.location);
assert.equal(redirect.origin, 'https://github.com');
assert.equal(redirect.searchParams.get('redirect_uri'), origin + '/auth/github/callback');
assert.equal(redirect.searchParams.get('code_challenge_method'), 'S256');
assert.match(login.headers['set-cookie'][0], /^__Host-nix_ci_live_oauth=.*; Secure$/);

const body = JSON.stringify({ zen: 'offline image check' });
const headers = { 'x-github-event': 'ping', 'x-github-delivery': 'image-test', 'content-type': 'application/json' };
assert.equal((await probe('/webhooks/github', headers, body)).status, 401);
headers['x-hub-signature-256'] = 'sha256=' + createHmac('sha256', process.env.NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET).update(body).digest('hex');
assert.equal((await probe('/webhooks/github', headers, body)).status, 200);

const client = new ReportingClient('127.0.0.1:50051', grpc.credentials.createInsecure());
try {
  const code = await new Promise(resolve => client.registerInvocation({}, { deadline: Date.now() + 5000 }, error => resolve(error?.code)));
  assert.equal(code, grpc.status.UNAUTHENTICATED);
} finally {
  client.close();
}
