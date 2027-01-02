// Exercise the shipped binary from the reporter integration tests and proofs.
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { randomBytes } from 'node:crypto';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
export async function startCollector({ databasePath, httpPort = 0, grpcPort = 0, auth, staticDirectory }) {
  const env = {
    PATH: process.env.PATH, HOME: process.env.HOME,
    NIX_CI_LIVE_BIND: '127.0.0.1', NIX_CI_LIVE_DB: databasePath,
    NIX_CI_LIVE_HTTP_PORT: String(httpPort), NIX_CI_LIVE_GRPC_PORT: String(grpcPort),
    NIX_CI_LIVE_AUTH_MODE: auth.mode, NIX_CI_LIVE_REPOSITORIES: auth.repositories.join(','),
    NIX_CI_LIVE_DEV_TOKEN_FILE: auth.tokenFile, NIX_CI_LIVE_OIDC_AUDIENCE: auth.audience,
    NIX_CI_LIVE_DIST: staticDirectory,
  };
  const bin = 'collector/target/release/nix-ci-live';
  // The standalone Action test checks out the reporter source without the CI build step.
  const child = existsSync(root + bin)
    ? spawn(root + bin, [], { cwd: root, env })
    : spawn('cargo', ['run', '--locked', '--manifest-path', 'collector/Cargo.toml'], { cwd: root, env });
  let errors = '';
  child.stderr.on('data', chunk => { errors = (errors + chunk).slice(-4096); });
  const exited = once(child, 'exit');
  async function close() {
    if (child.exitCode === null) child.kill('SIGTERM');
    await exited;
  }
  const lines = createInterface({ input: child.stdout });
  const timeout = setTimeout(() => child.kill('SIGTERM'), 210000);
  try {
    let httpAddress;
    for await (const line of lines) {
      if (line.startsWith('Live report: ')) httpAddress = line.slice(13);
      const grpcAddress = /^Authenticated reporter ingress: (\S+)/.exec(line)?.[1];
      if (httpAddress && grpcAddress) return { httpAddress, grpcAddress, close };
    }
    throw new Error(errors || 'Collector failed to bind');
  } finally {
    clearTimeout(timeout);
  }
}

// Seed browser fixtures through the same compressed transport as an Action.
export async function browserFixture(t, repository) {
  const { GrpcTransport } = await import('../uploader.mjs');
  const directory = await mkdtemp(join(tmpdir(), 'nix-ci-browser-'));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const tokenFile = join(directory, 'token');
  const token = randomBytes(32).toString('hex');
  await writeFile(tokenFile, token, { mode: 0o600 });
  const collector = await startCollector({
    databasePath: join(directory, 'events.sqlite'),
    auth: { mode: 'dev', tokenFile, repositories: [repository] },
  });
  const client = new GrpcTransport({ endpoint: collector.grpcAddress, token: () => token });
  t.after(async () => { client.close(); await collector.close(); });
  return { httpAddress: collector.httpAddress, client };
}
