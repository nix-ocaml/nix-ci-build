import { constants } from 'node:fs';
import { lstat, open, readdir, realpath } from 'node:fs/promises';
import { join } from 'node:path';
import { LOG_BYTES, LOG_PATH } from './logs.mjs';

const identity = info => [info.dev, info.ino, info.birthtimeMs].join(':');
const version = info => [info.size, info.mtimeMs, info.ctimeMs].join(':');

// Only this invocation's main report directory is eligible. Never inspect
// downloaded plan artifacts, arbitrary *.log files or pre-existing logs.
export class LogWatcher {
  constructor({ directory, emit, ready, onWarning }) {
    Object.assign(this, { directory, emit, ready, onWarning });
    this.next = 0;
    this.states = new Map();
  }

  async initialize() {
    this.logs = join(await realpath(this.directory), 'logs');
    try {
      const info = await lstat(this.logs);
      if (!info.isDirectory()) return;
      this.old = new Set(await readdir(this.logs));
    } catch (error) {
      if (error.code !== 'ENOENT') return;
      this.old = new Set();
    }
  }

  observe({ kind, drvPath, activityType, labels }) {
    if (!this.old || typeof drvPath !== 'string' || !LOG_PATH.test(drvPath)) return;
    // ReportWatcher prefixes sources with their directory index. Other
    // directories may contain downloaded plans or previous worker reports.
    if (/^[1-9]\d*:/.test(labels?.sourceStream)) return;
    const build = activityType === 'build' && ['activity_start', 'activity_stop', 'activity_snapshot'].includes(kind);
    if (!(kind === 'failure' || kind === 'phase' || build)) return;
    const file = drvPath.slice('/nix/store/'.length) + '.log';
    if (this.old.has(file) || this.states.has(file)) return;
    this.states.set(file, { drvPath, offset: 0 });
  }

  async poll(final = false) {
    if (!this.old || !this.states.size || (!final && Date.now() < this.next) || !await this.ready(final)) return;
    try {
      if (await realpath(this.logs) !== this.logs) return;
      // Rotate through the queue so one busy build cannot starve the rest.
      // Limit work per live pass only. The final pass drains every file.
      let files = Math.min(this.states.size, final ? Infinity : 128);
      let chunks = final ? Infinity : 16;
      for (const [file, state] of this.states) {
        if (!files || !chunks) break;
        files--;
        try {
          const count = await this.stream(join(this.logs, file), state, chunks);
          if (count === false) return false;
          chunks -= count;
        } catch (error) {
          if (error.code !== 'ENOENT') this.onWarning('A derivation log could not be read.');
        }
        this.states.delete(file);
        this.states.set(file, state);
      }
      if (!final && chunks && this.states.size <= 128) this.next = Date.now() + 1000;
    } catch (error) {
      if (error.code !== 'ENOENT') this.onWarning('Derivation logs are unavailable.');
    }
  }

  async stream(path, state, budget) {
    const info = await lstat(path);
    if (!info.isFile() || info.nlink !== 1 || (!info.size && !state.offset)) return 0;
    if (state.id === identity(info) && state.version === version(info) && state.offset === info.size) return 0;
    const handle = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
      const check = await handle.stat();
      const id = identity(check), stamp = version(check);
      if (id !== identity(info) || !check.isFile() || check.nlink !== 1 || await realpath(path) !== path) return 0;
      let offset = state.id === id && check.size >= state.offset ? state.offset : 0;
      // Truncate-and-regrow can leave the inode unchanged and exceed the
      // previous offset between polls. Check at most 64 bytes at the seam.
      if (offset && state.version !== stamp) {
        const sample = Buffer.alloc(state.boundary.length);
        const { bytesRead } = await handle.read(sample, 0, sample.length, offset - sample.length);
        if (bytesRead !== sample.length || !sample.equals(state.boundary)) offset = 0;
      }
      let count = 0;
      // Offset zero starts a new version. An empty reset clears an earlier
      // nonempty log even if the builder never writes another byte.
      while (count < budget && (offset < check.size || (!check.size && state.offset))) {
        const buffer = Buffer.alloc(Math.min(LOG_BYTES, check.size - offset));
        const { bytesRead } = await handle.read(buffer, 0, buffer.length, offset);
        if (!bytesRead && buffer.length) break;
        const logChunk = buffer.subarray(0, bytesRead);
        const accepted = await this.emit({ kind: 'log_chunk', drvPath: state.drvPath,
          logOffset: offset, logChunk, occurredAtMs: Date.now() });
        if (accepted === false) return false;
        const boundary = offset && bytesRead < 64
          ? Buffer.concat([state.boundary.subarray(bytesRead - 64), logChunk])
          : Buffer.from(logChunk.subarray(-64));
        offset += bytesRead;
        count++;
        Object.assign(state, { id, version: stamp, offset, boundary });
      }
      if (offset === check.size) state.version = stamp;
      return count;
    } finally { await handle.close(); }
  }
}
