import { constants } from 'node:fs';
import { lstat, open, readdir, realpath } from 'node:fs/promises';
import { join } from 'node:path';
import { LOG_BYTES, LOG_PATH, redactLog } from './logs.mjs';

// Only this invocation's main report directory is eligible. Never inspect
// downloaded plan artifacts, arbitrary *.log files or pre-existing logs.
export class LogWatcher {
  constructor({ directory, emit, secrets, ready, onWarning }) {
    Object.assign(this, { directory, emit, secrets, ready, onWarning });
    this.next = 0;
    this.states = new Map();
    this.remaining = 16 * 1024 * 1024;
  }

  async initialize() {
    this.root = await realpath(this.directory);
    this.logs = join(this.root, 'logs');
    try {
      const info = await lstat(this.logs);
      if (!info.isDirectory()) return;
      this.old = new Set(await readdir(this.logs));
    } catch (error) {
      if (error.code !== 'ENOENT') return;
      this.old = new Set();
    }
  }

  observe({ kind, drvPath, activityType }) {
    if (!this.old || !LOG_PATH.test(drvPath)) return;
    if (!(kind === 'failure' || kind === 'phase' || (kind.startsWith('activity_') && activityType === 'build'))) return;
    const file = drvPath.slice('/nix/store/'.length) + '.log';
    if (this.old.has(file) || this.states.has(file)) return;
    if (this.states.size === 256) this.states.delete(this.states.keys().next().value);
    this.states.set(file, { drvPath });
  }

  async poll(final) {
    if (!this.old || !this.states.size || (!final && Date.now() < this.next) || !await this.ready(final)) return;
    this.next = Date.now() + 2000;
    // Reserve a final snapshot even if verbose builds exhausted the live budget.
    if (final) this.remaining += 8 * 1024 * 1024;
    try {
      if (await realpath(this.logs) !== this.logs) return;
      for (const [file, state] of this.states) {
        if (this.remaining < LOG_BYTES) break;
        try { await this.snapshot(join(this.logs, file), state, final); }
        catch (error) { if (error.code !== 'ENOENT') this.onWarning('A derivation log could not be read.'); }
      }
    } catch (error) {
      if (error.code !== 'ENOENT') this.onWarning('Derivation logs are unavailable.');
    }
  }

  async snapshot(path, state, final) {
    const info = await lstat(path);
    if (!info.isFile() || info.nlink !== 1 || !info.size) return;
    const version = [info.ino, info.size, info.mtimeMs].join(':');
    if (version === state.version && !(final && state.partial)) return;
    const handle = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    let bytes;
    try {
      const check = await handle.stat();
      if (check.ino !== info.ino || check.dev !== info.dev || !check.isFile() || check.nlink !== 1
        || await realpath(path) !== path) return;
      const length = Math.min(LOG_BYTES, info.size);
      bytes = Buffer.alloc(length);
      if ((await handle.read(bytes, 0, length, info.size - length)).bytesRead !== length) return;
    } finally { await handle.close(); }
    const truncated = info.size > LOG_BYTES;
    if (truncated) {
      const first = bytes.indexOf(10);
      if (first < 0) return;
      bytes = bytes.subarray(first + 1);
    }
    // Do not publish an incomplete line: a write can split a token, its
    // redaction prefix or even a single UTF-8 character between polls.
    state.partial = bytes.at(-1) !== 10;
    if (!final && state.partial) bytes = bytes.subarray(0, bytes.lastIndexOf(10) + 1);
    state.version = version;
    if (!bytes.length) return;
    const logTail = redactLog(bytes.toString('utf8'), this.secrets);
    const size = Buffer.byteLength(logTail);
    if (!size || size > LOG_BYTES || logTail === state.last) return;
    this.remaining -= size;
    state.last = logTail;
    await this.emit({ kind: 'log_tail', occurredAtMs: Date.now(), drvPath: state.drvPath, logTail, logTruncated: truncated });
  }
}
