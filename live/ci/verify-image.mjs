// Read on stdin from the runtime image's working directory, with no network.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { get } from 'node:http';
import { randomBytes } from 'node:crypto';
import { sharedPlanId } from './normalize.mjs';
import { collectorConfigFromEnv, startCollector } from './server.mjs';
import { grpc, ReportingClient } from './protocol.mjs';

assert.notEqual(process.getuid(), 0);
const manifest = { version: 1, plan: { groups: [] }, graph: {} };
const evidence = execFileSync('./plan-import/target/release/nix-ci-plan-import', {
  input: JSON.stringify(manifest), encoding: 'utf8', timeout: 5000,
});
assert.equal(JSON.parse(evidence.trim().split('\n').at(-1)).planId, sharedPlanId(manifest));

const config = collectorConfigFromEnv({
  ...process.env,
  NIX_CI_LIVE_GITHUB_APP_ID: '1',
  NIX_CI_LIVE_GITHUB_CLIENT_ID: 'test',
  NIX_CI_LIVE_GITHUB_CLIENT_SECRET: 'test',
  NIX_CI_LIVE_SESSION_SECRET: randomBytes(32).toString('hex'),
  NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET: randomBytes(32).toString('hex'),
});
assert.equal(config.databasePath, '/data/events.sqlite');
assert.equal(config.host, '0.0.0.0');
const collector = await startCollector({ ...config, githubAppOptions: { fetch: async () => Response.json([]) } });
const client = new ReportingClient('127.0.0.1:50051', grpc.credentials.createInsecure());

function status(path, host = new URL(config.githubApp.publicUrl).host) {
  return new Promise((resolve, reject) => {
    get({ hostname: '127.0.0.1', port: 8799, path, headers: { host } }, response => {
      response.resume();
      response.on('end', () => resolve(response.statusCode));
    }).on('error', reject);
  });
}

try {
  assert.equal(await status('/healthz'), 200);
  assert.equal(await status('/healthz', 'localhost:8799'), 403);
  assert.equal(await status('/'), 200);
  assert.equal(await status('/app.js'), 200);
  assert.equal(await status('/api/runs'), 401);
  assert.equal(await status('/api/admin/health'), 401);
  const code = await new Promise(resolve => client.registerInvocation({}, { deadline: Date.now() + 5000 }, error => resolve(error?.code)));
  assert.equal(code, grpc.status.UNAUTHENTICATED);
} finally {
  client.close();
  await collector.close();
}
