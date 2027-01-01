// One-time operator command. Keep the literal secrets out of shell history,
// command-line arguments, build context and GitHub Actions.
import { execFileSync } from 'node:child_process';
import { createPrivateKey } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { parseEnv } from 'node:util';
import { githubAppConfigFromEnv } from '../github-app.mjs';

if (process.argv.length !== 3) throw new Error('Pass the path to the private GitHub App environment file');
const env = parseEnv(readFileSync(process.argv[2], 'utf8'));
const config = githubAppConfigFromEnv(env);
const app = /^https:\/\/([a-z0-9-]+)\.fly\.dev$/.exec(config.publicUrl)?.[1];
if (!app) throw new Error('Expected a GitHub service configured with its HTTPS fly.dev origin');
const pem = readFileSync(config.privateKeyFile);
if (createPrivateKey(pem).asymmetricKeyType !== 'rsa') throw new Error('Expected an RSA App key');

const secrets = {
  NIX_CI_LIVE_GITHUB_APP_ID: config.appId,
  NIX_CI_LIVE_GITHUB_CLIENT_ID: config.clientId,
  NIX_CI_LIVE_GITHUB_CLIENT_SECRET: config.clientSecret,
  NIX_CI_LIVE_GITHUB_WEBHOOK_SECRET: config.webhookSecret,
  NIX_CI_LIVE_SESSION_SECRET: config.sessionSecret,
  NIX_CI_LIVE_ADMIN_IDS: config.adminIds.join(','),
  GITHUB_APP_PEM_BASE64: pem.toString('base64'),
};
const input = Object.entries(secrets).map(([name, value]) => {
  if (/[\r\n\0]/.test(value)) throw new Error('Expected a single line for ' + name);
  return name + '=' + JSON.stringify(value);
}).join('\n') + '\n';
execFileSync('flyctl', ['secrets', 'import', '--stage', '--app', app], { input, stdio: ['pipe', 'inherit', 'inherit'] });
