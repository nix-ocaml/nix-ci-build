import { setImmediate as yieldTurn } from 'node:timers/promises';
import { promisify } from 'node:util';
import { zstdCompress, zstdDecompressSync } from 'node:zlib';
import { digest } from './evidence.mjs';
import { readBlock } from './graph-storage.mjs';

const compress = promisify(zstdCompress);
const MiB = 1024 * 1024;
const maxIndex = 16 * MiB;
const maxDisk = 32 * MiB;
const pageSize = 1024;

// Only keep a few recently viewed, decoded plans on the collector's heap.
export class Recent {
  constructor(budget) {
    this.capacity = budget;
    this.budget = budget;
    this.items = new Map();
  }

  get(key) {
    const entry = this.items.get(key);
    if (!entry) return;
    this.items.delete(key);
    this.items.set(key, entry);
    return entry.value;
  }

  set(key, value, cost) {
    if (cost > this.capacity) return;
    this.delete(key);
    while (this.budget < cost) this.delete(this.items.keys().next().value);
    this.items.set(key, { value, cost });
    this.budget -= cost;
  }

  delete(key) {
    const entry = this.items.get(key);
    if (entry) this.budget += entry.cost;
    this.items.delete(key);
  }
}

// A graph can occur in many runs with different outcomes. Persist its search
// fields, locations and inverse edges once. Output paths and forward edges
// stay in the original blocks. Ordinals are local to this exact dictionary.
export function graphKey(blocks, inline, plannerCount) {
  return digest(JSON.stringify([2, blocks, inline, plannerCount]));
}

function catalog(rows, roots = rows.filter(row => row.attributes.length).length) {
  const byPath = new Map(rows.map(row => [row.drvPath, row]));
  return { rows, byPath, roots };
}

class Builder {
  rows = [];
  seen = new Set();
  parents = new Map();
  edges = 0;
  bytes = 0;

  add(definitions, block, bytes) {
    this.bytes += bytes;
    if (this.bytes > 96 * MiB) throw new Error('Graph exceeds package index limit');
    for (const [offset, definition] of definitions.entries()) {
      const { drvPath, name, system, attributes = [], dependencies = [] } = definition;
      if (this.seen.has(drvPath)) continue;
      this.seen.add(drvPath);
      this.edges += dependencies.length;
      if (this.edges > 524288 || this.rows.length >= 65536) throw new Error('Too many package edges or nodes');
      const row = { drvPath, name, system, attributes, block, offset };
      if (definition.identities?.length) row.identities = definition.identities;
      this.rows.push(row);
      const inputs = new Set(dependencies);
      row.inputCount = inputs.size;
      for (const path of inputs) {
        const parents = this.parents.get(path) || [];
        parents.push(row);
        this.parents.set(path, parents);
      }
    }
  }

  finish() {
    this.rows.sort((a, b) => a.drvPath < b.drvPath ? -1 : 1);
    const positions = new Map(this.rows.map((row, i) => [row, i]));
    for (const row of this.rows) row.reverse = this.parents.get(row.drvPath)?.map(parent => positions.get(parent)) || [];
    this.parents.clear();
    this.seen.clear();
    return this.rows;
  }
}

export class PackageIndex {
  constructor(store, remote, signal) {
    this.store = store;
    this.db = store.db;
    this.remote = remote;
    this.signal = signal;
    this.hot = new Recent(48 * MiB);
    this.details = new Recent(4 * MiB);
    this.failures = new Recent(64);
    this.pending = new Set();
    this.queue = Promise.resolve();
    this.slots = Array.from({ length: 4 }, () => Promise.resolve());
    this.reads = new Map();
    this.db.exec(`
      CREATE TABLE IF NOT EXISTS package_index_pages (
        id TEXT NOT NULL, page INTEGER NOT NULL, roots INTEGER NOT NULL,
        last_path TEXT NOT NULL, data BLOB NOT NULL,
        PRIMARY KEY(id, page)
      ) STRICT;
    `);
  }

  // Share the same bounded readers between interactive lookups and indexing.
  async read(id) {
    this.signal.throwIfAborted();
    if (this.reads.has(id)) return this.reads.get(id);
    if (this.reads.size >= 32) throw new Error('Package readers busy');
    const task = this.slots.shift().then(() => {
      this.signal.throwIfAborted();
      return readBlock(this.db, this.remote, id, this.signal);
    }).finally(() => this.reads.delete(id));
    this.slots.push(task.catch(() => {}));
    this.reads.set(id, task);
    return task;
  }

  async definition(source, row) {
    if (row.block === null) return source.inline.find(item => item.drvPath === row.drvPath);
    const id = source.blocks[row.block];
    let block = this.details.get(id);
    if (!block) {
      const data = await this.read(id);
      block = JSON.parse(data);
      this.details.set(id, block, data.length);
    }
    return block.find(item => item.drvPath === row.drvPath);
  }

  async build({ key, blocks, inline, plannerCount }) {
    const builder = new Builder();
    builder.add(inline.slice(0, plannerCount), null, Buffer.byteLength(JSON.stringify(inline)));
    // One plan at a time. Preserve block order even if R2 finishes requests
    // out of order. Let health checks and ingestion run between small batches.
    for (let i = 0; i < blocks.length; i += 4) {
      await yieldTurn();
      const batch = blocks.slice(i, i + 4);
      const data = await Promise.all(batch.map(id => this.read(id)));
      data.forEach((bytes, j) => builder.add(JSON.parse(bytes), i + j, bytes.length));
    }
    builder.add(inline.slice(plannerCount), null, 0);
    await yieldTurn();
    const result = catalog(builder.finish());
    const pages = [];
    let size = 0;
    for (let i = 0; i < result.rows.length; i += pageSize) {
      const page = result.rows.slice(i, i + pageSize);
      const json = JSON.stringify(page);
      size += Buffer.byteLength(json);
      if (size > maxIndex) throw new Error('Package index exceeds size limit');
      pages.push({ last: page.at(-1).drvPath, data: await compress(json) });
      this.signal.throwIfAborted();
    }
    // Readers see a complete graph or no graph, even across a restart.
    this.store.transaction(() => {
      const save = this.db.prepare('INSERT INTO package_index_pages (id, page, roots, last_path, data) VALUES (?, ?, ?, ?, ?)');
      pages.forEach(({ last, data }, i) => save.run(key, i, result.roots, last, data));
      this.db.prepare(`DELETE FROM package_index_pages WHERE id IN (
        SELECT id FROM (
          SELECT id, sum(sum(length(data))) OVER (ORDER BY max(rowid) DESC) AS bytes
          FROM package_index_pages GROUP BY id
        ) WHERE bytes > ?
      )`).run(maxDisk);
    });
    this.hot.set(key, result, 2 * size + 256 * result.rows.length);
  }

  lookup(source, historyPath) {
    const { key, blocks, inline, plannerCount } = source;
    const hit = this.hot.get(key);
    if (hit) return { catalog: hit };
    if (this.pending.has(key)) return { pending: true };
    if (this.failures.get(key) > Date.now()) return { unavailable: true };
    try {
      if (!blocks.length) {
        const builder = new Builder();
        const size = Buffer.byteLength(JSON.stringify(inline));
        builder.add(inline, null, size);
        const result = catalog(builder.finish());
        this.hot.set(key, result, 1024 + size * 2 + 256 * result.rows.length);
        return { catalog: result };
      }
      let size = 0;
      const decode = page => {
        const json = zstdDecompressSync(page.data, { maxOutputLength: maxIndex - size });
        size += json.length;
        return JSON.parse(json);
      };
      // Unchanged paths in history need only their own page. Version changes
      // require all names and attributes to rule out ambiguous matches.
      if (historyPath) {
        const page = this.db.prepare(`SELECT data, roots FROM package_index_pages
          WHERE id = ? AND last_path >= ? ORDER BY page LIMIT 1`).get(key, historyPath);
        if (page) {
          const result = catalog(decode(page), page.roots);
          if (result.byPath.has(historyPath)) return { catalog: result, partial: true };
          size = 0;
        }
      }
      const saved = this.db.prepare('SELECT data FROM package_index_pages WHERE id = ? ORDER BY page').all(key);
      if (saved.length) {
        const result = catalog(saved.flatMap(decode));
        this.hot.set(key, result, size * 2 + 256 * result.rows.length);
        return { catalog: result };
      }
    } catch {
      if (!blocks.length) return { unavailable: true };
      // The cache is disposable. Rebuild damaged pages from verified blocks.
      this.db.prepare('DELETE FROM package_index_pages WHERE id = ?').run(key);
    }
    if (this.pending.size >= 16) return { unavailable: true };
    this.pending.add(key);
    this.queue = this.queue.then(() => {
      this.signal.throwIfAborted();
      return this.build({ key, blocks, inline, plannerCount });
    }).catch(() => this.failures.set(key, Date.now() + 30000, 1))
      .finally(() => this.pending.delete(key));
    return { pending: true };
  }
}
