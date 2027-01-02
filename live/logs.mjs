import { stripVTControlCharacters } from 'node:util';

export const LOG_BYTES = 32 * 1024;
export const LOG_PATH = /^\/nix\/store\/[0-9a-df-np-sv-z]{32}-[a-zA-Z0-9+._?=-]{1,211}\.drv$/;

export function allowLogs(env, event) {
  if (env.NIX_CI_LIVE_LOGS !== '1') return false;
  if (!env.GITHUB_ACTIONS) return true;
  if (env.GITHUB_EVENT_NAME === 'pull_request') {
    return Boolean(env.GITHUB_REPOSITORY_ID && event.pull_request?.head?.repo?.id
      && String(event.pull_request.head.repo.id) === env.GITHUB_REPOSITORY_ID);
  }
  return ['push', 'workflow_dispatch', 'schedule'].includes(env.GITHUB_EVENT_NAME);
}

const sensitive = /(?:token|secret|password|passwd|credential|authorization|cookie|key|signature)/i;

export function secretValues(...environments) {
  return [...new Set(environments.flatMap(env => Object.entries(env)
    .filter(([name, value]) => sensitive.test(name) && typeof value === 'string')
    .flatMap(([, value]) => value.split(/\r?\n/))
    .filter(value => value.length >= 4)))];
}

// Keep only basic SGR colors. Scan the visible text, so changing colors
// partway through a credential cannot hide it from the matcher. Drop the
// whole affected line to cover quoted values, URLs and multiple assignments.
// This is defense in depth. Arbitrary build output is never safe by default.
const credential = /(?:token|secret|password|passwd|credential|authorization|cookie|api[-_]?key|access[-_]?key|private[-_]?key|signing[-_]?key|signature)["']?\s*[:=]|\b(?:Bearer|Basic)\s+\S+|:\/\/[^\s/@]+@|(?:gh[pousr]_|github_pat_|AKIA|ASIA|xox[baprs]-|eyJ)[\w.-]{8,}/i;
const encodedKey = /^[A-Za-z0-9+/]{60,}={0,2}$|:[A-Za-z0-9+/]{80,}={0,2}$/;

export function redactLog(text, secrets = []) {
  let key = false;
  return text.replaceAll('\r\n', '\n').replaceAll('\r', '\n').split('\n').map(line => {
    const visible = stripVTControlCharacters(line).replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]/g, '');
    if (/-----BEGIN [^-]*PRIVATE KEY-----/.test(visible)) key = true;
    if (key || /-----END [^-]*PRIVATE KEY-----/.test(visible)) {
      if (/-----END [^-]*PRIVATE KEY-----/.test(visible)) key = false;
      return '***';
    }
    if (credential.test(visible) || encodedKey.test(visible.trim()) || secrets.some(value => visible.includes(value))) return '***';
    return line.replace(/\x1b\[[0-9;]{0,20}m/g, '') === visible ? line : visible;
  }).join('\n');
}
