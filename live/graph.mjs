import { setImmediate as yieldTurn } from 'node:timers/promises';
import { HttpError } from './service.mjs';

const pageSize = 24;
const pathLimit = 64;
const compareLimit = 24; // Pairs of definitions, potentially in distinct remote blocks.
const nodeLimit = 96;
const edgeLimit = 4096;

function node(row, drvPath = row.drvPath) {
  return { drvPath, indexed: !!row, name: row?.name, system: row?.system };
}

// A path through the graph must be made of recorded edges. In particular, a
// shared name, attribute or requested output never establishes a dependency.
// Reverse edges are already indexed. Transpose once per forward traversal
// instead of decoding a block (possibly remote) for every vertex visited.
async function explore(index, view, root, focus, consumers, q, offset) {
  const { rows, byPath } = view.catalog;
  const inputs = [];
  if (!consumers) {
    for (let i = 0; i < rows.length; i++)
      for (const parent of rows[i].reverse)
        (inputs[parent] ??= []).push(i);
  }
  const edges = i => consumers ? rows[i].reverse : inputs[i] || [];
  const start = rows.indexOf(root);
  const end = rows.indexOf(focus);
  const from = new Int32Array(rows.length).fill(-1);
  const hops = new Uint32Array(rows.length);
  from[start] = start;
  const queue = [start];
  let roots = 0, missingEdges = 0;
  for (let head = 0; head < queue.length; head++) {
    const i = queue[head];
    if (i !== start && rows[i].attributes.length) roots++;
    const next = edges(i);
    if (!consumers && rows[i].inputCount > next.length) missingEdges += rows[i].inputCount - next.length;
    for (const j of next) {
      if (from[j] !== -1) continue;
      from[j] = i;
      hops[j] = hops[i] + 1;
      queue.push(j);
    }
  }
  if (from[end] === -1) return { disconnected: true };
  const path = [];
  let skipped = 0;
  for (let i = end; i !== start; i = from[i]) {
    if (path.length < pathLimit - 1) path.push(node(rows[i]));
    else skipped++;
  }
  path.push(node(root));
  path.reverse();

  // Search the entire reachable subgraph. Default to direct neighbours of
  // the selected vertex, including terminal references absent from the index.
  const candidates = [];
  function add(row, drvPath, distance) {
    if (q && !drvPath.toLowerCase().includes(q) && !row?.name?.toLowerCase().includes(q) &&
        !row?.attributes.some(value => value.toLowerCase().includes(q)) &&
        !row?.identities?.some(id => id.set.toLowerCase().includes(q))) return;
    candidates.push({ row, drvPath, distance });
  }
  for (const i of q ? queue : edges(end)) if (i !== start || !q) add(rows[i], rows[i].drvPath, hops[i]);
  let unavailable = false;
  if (!consumers && focus.inputCount > edges(end).length) {
    try {
      const definition = await index.definition(view, focus);
      if (!definition?.dependencies) unavailable = true;
      for (const path of new Set(definition?.dependencies || [])) if (!byPath.has(path)) add(null, path, hops[end] + 1);
    } catch { unavailable = true; }
  }
  candidates.sort((a, b) => a.distance - b.distance ||
    (a.row?.name || a.drvPath).localeCompare(b.row?.name || b.drvPath) || a.drvPath.localeCompare(b.drvPath));
  const items = candidates.slice(offset, offset + pageSize).map(({ row, drvPath, distance }) =>
    ({ ...node(row, drvPath), distance }));
  return { path, skipped, hops: hops[end], reachable: queue.length - 1, roots, missingEdges,
    matched: candidates.length, offset, limit: pageSize, items, unavailable };
}

function inputs(definition) {
  const entries = new Map();
  for (const [i, path] of definition.dependencies.entries()) {
    const outputs = definition.inputOutputs?.[i]?.outputs;
    if (!entries.has(path)) entries.set(path, outputs && new Set());
    if (!outputs) entries.set(path, undefined);
    else for (const output of outputs) entries.get(path)?.add(output);
  }
  for (const [path, outputs] of entries) if (outputs) entries.set(path, [...outputs].sort());
  return entries;
}

// Follow changed input pairs breadth first. A shared subgraph is compared
// once, so each result retains a shortest witness from the selected package.
// Never descend into a name collision or pair by position in an input list.
async function trace(index, view, current, baseline, match) {
  if (!baseline) return { reason: 'noBaseline' };
  const previous = match(baseline, current);
  if (!previous.package) return { reason: previous.match };
  if (previous.package.drvPath === current.drvPath) return { reason: 'same' };
  const nodes = [];
  const queue = [];
  const seen = new Set();
  let truncated = false, unavailable = false, unknownSelectors = 0, shared = 0, edges = 0;
  function append(parent, oldPath, path, kind, via, oldOutputs, outputs) {
    if (nodes.length >= nodeLimit) { truncated = true; return; }
    const before = oldPath && baseline.catalog.byPath.get(oldPath);
    const after = path && view.catalog.byPath.get(path);
    const item = { parent, kind, via, before: oldPath && node(before, oldPath), after: path && node(after, path),
      oldOutputs, outputs };
    if (kind === 'changed') {
      if (!before || !after) item.kind = 'missing';
      else if (seen.has(path)) { shared++; item.kind = 'shared'; }
      else if (queue.length >= compareLimit) { truncated = true; item.kind = 'limit'; }
      else {
        seen.add(path);
        queue.push({ id: nodes.length, before, after });
      }
    }
    nodes.push(item);
  }
  append(null, previous.package.drvPath, current.drvPath, 'changed', previous.match);
  async function read({ before, after }) {
    try {
      return await Promise.all([index.definition(baseline, before), index.definition(view, after)]);
    } catch {
      unavailable = true;
      return [];
    }
  }
  let compared = 0;
  for (let head = 0; head < queue.length;) {
    if (edges >= edgeLimit || nodes.length >= nodeLimit) {
      truncated = true;
      for (const { id } of queue.slice(head)) nodes[id].kind = 'limit';
      break;
    }
    await yieldTurn();
    index.signal.throwIfAborted();
    const batch = queue.slice(head, head + 2);
    const pairs = await Promise.all(batch.map(read));
    head += batch.length;
    for (const [i, [before, after]] of pairs.entries()) {
      const { id } = batch[i];
      if (!before?.dependencies || !after?.dependencies) { nodes[id].kind = 'missing'; continue; }
      edges += before.dependencies.length + after.dependencies.length;
      if (edges > edgeLimit) { nodes[id].kind = 'limit'; truncated = true; continue; }
      compared++;
      const older = inputs(before), newer = inputs(after);
      let changed = false;
      for (const [path, outputs] of newer) {
        if (older.has(path)) {
          const oldOutputs = older.get(path);
          older.delete(path);
          newer.delete(path);
          if (!outputs || !oldOutputs) { unknownSelectors++; continue; }
          if (JSON.stringify(oldOutputs) === JSON.stringify(outputs)) continue;
          append(id, path, path, 'outputs', 'path', oldOutputs, outputs);
          changed = true;
        }
      }
      if (newer.size || older.size) changed = true;
      for (const [path, outputs] of newer) {
        if (nodes.length >= nodeLimit) { truncated = true; break; }
        const row = view.catalog.byPath.get(path);
        const prior = row && match(baseline, row);
        const oldPath = prior?.package?.drvPath;
        const oldRow = baseline.catalog.byPath.get(oldPath);
        // A previous match must itself resolve back to this same input.
        const reciprocal = oldRow && older.has(oldPath) && match(view, oldRow);
        if (reciprocal?.package?.drvPath === path) {
          append(id, oldPath, path, 'changed', prior.match, older.get(oldPath), outputs);
          older.delete(oldPath);
        } else {
          const ambiguous = prior?.match === 'ambiguous' || reciprocal?.match === 'ambiguous';
          append(id, null, path, 'added', ambiguous ? 'ambiguous' : null, null, outputs);
        }
      }
      for (const [path, oldOutputs] of older) append(id, path, null, 'removed', null, oldOutputs);
      if (!changed) nodes[id].kind = 'local';
    }
  }
  return { nodes, compared, shared, unknownSelectors, unavailable, truncated };
}

export async function graphQuery(packages, view, current, query, baseline, match) {
  const direction = query.get('direction') || 'inputs';
  const target = query.get('target');
  const q = (query.get('q') || '').trim().toLowerCase();
  const offset = Number(query.get('offset') || 0);
  if (!['inputs', 'consumers', 'changes'].includes(direction) || target?.length > 2048 || q.length > 2048 ||
      !Number.isSafeInteger(offset) || offset < 0)
    throw new HttpError(400, 'Invalid graph query');
  if (view.pending || baseline?.pending) return { pending: true };
  if (view.unavailable || baseline?.unavailable) return { unavailable: true };
  const root = view.catalog.byPath.get(current?.drvPath);
  if (!root) return { missing: true };
  if (direction === 'changes') return trace(packages.index, view, current, baseline, match);
  const focus = target && !q ? view.catalog.byPath.get(target) : root;
  if (!focus) return { disconnected: true };
  return explore(packages.index, view, root, focus, direction === 'consumers', q, offset);
}
