import { setImmediate as yieldTurn } from 'node:timers/promises';
import { HttpError } from './service.mjs';

const kinds = ['changed', 'added', 'removed', 'unchanged'];
const availability = ['uncached', 'unknown', 'cached'];

function filters(query) {
  const status = query.get('status') ?? 'affected';
  const cache = query.get('cache');
  const q = (query.get('q') || '').trim().toLowerCase();
  const limit = query.get('limit') ?? '40';
  const offset = query.get('offset') ?? '0';
  if (![...kinds, 'affected', 'all'].includes(status) || (cache && !availability.includes(cache)) || q.length > 2048
      || !/^\d+$/.test(limit) || Number(limit) < 1 || Number(limit) > 100
      || !/^\d+$/.test(offset) || !Number.isSafeInteger(Number(offset))) throw new HttpError(400, 'Invalid impact query');
  return { status, cache, q, limit: Number(limit), offset: Number(offset), brief: query.has('brief') };
}

function sameOutputs(left, right) {
  if (!left?.length || !right?.length) return !left?.length && !right?.length;
  if (left.length === right.length && left.every((value, i) => right[i] === value)) return true;
  const names = new Set(left);
  return names.size === new Set(right).size && right.every(value => names.has(value));
}

// Show the actual selector change for a stable path. Keep a single alias
// with thousands of output names from dominating a page of results.
function selectorChanges(before, after) {
  const old = new Set(before), current = new Set(after);
  const changes = [];
  for (const output of old) if (!current.has(output)) changes.push('−' + output);
  for (const output of current) if (!old.has(output)) changes.push('+' + output);
  const list = changes.join(' ');
  return list.length <= 128 ? list : list.slice(0, 127) + '…';
}

// No matching by display name, system, or position. A version bump can
// change all three and still be the same request in the same package set.
function requests(view) {
  const entries = new Map();
  for (const row of view.catalog.rows) {
    if (!row.attributes?.length) continue;
    if (row.identities?.length !== row.attributes.length) return null;
    for (const [i, { set, attr, outputs }] of row.identities.entries()) {
      if (!set || typeof attr !== 'string' || row.attributes[i] !== (attr || set)) return null;
      const key = JSON.stringify([set, attr]);
      const existing = entries.get(key);
      if (existing && (existing.row !== row || !sameOutputs(existing.outputs, outputs))) return null;
      entries.set(key, { set, attr, row, outputs });
      if (entries.size > 131072) return null;
    }
  }
  return entries;
}

// Traverse back from all changed derivations together, including through
// non-root inputs. Each reported consumer counts once even in a diamond.
function downstream(rows, changed) {
  const queue = [...changed], seen = new Set(changed);
  const linked = new Set();
  for (let i = 0; i < queue.length; ++i) {
    for (const index of queue[i].reverse) {
      const parent = rows[index];
      if (changed.has(parent)) linked.add(parent);
      if (seen.has(parent)) continue;
      seen.add(parent);
      queue.push(parent);
    }
  }
  return linked.size;
}

function compare(a, b) {
  return kinds.indexOf(a.status) - kinds.indexOf(b.status)
    || availability.indexOf(a.cache) - availability.indexOf(b.cache)
    || b.consumers - a.consumers
    || (a.attr < b.attr ? -1 : a.attr > b.attr ? 1 : a.set < b.set ? -1 : a.set > b.set ? 1 : 0);
}

export async function impactQuery(packages, view, query, baseline, describe) {
  const { q, status, cache, limit, offset, brief } = filters(query);
  const incomplete = { complete: false, pending: false, unavailable: false, items: [] };
  if (!baseline) return { ...incomplete, warning: 'Choose an earlier run to compare plans.' };
  const pending = view.pending || baseline.pending;
  const unavailable = view.unavailable || baseline.unavailable;
  if (pending || unavailable) return { ...incomplete, pending, unavailable };
  for (const plan of [view, baseline]) {
    if (plan.plan?.total == null || plan.plan.total !== plan.catalog.roots) {
      return { ...incomplete, warning: 'Impact needs both complete plans. One or both runs are missing requested roots.' };
    }
  }
  const before = requests(baseline);
  await yieldTurn();
  packages.index.signal.throwIfAborted();
  const after = requests(view);
  if (!before || !after) {
    const same = view.catalog.rows.filter(row =>
      row.attributes?.length && baseline.catalog.byPath.get(row.drvPath)?.attributes?.length).length;
    return { ...incomplete, same, warning: 'One or both plans lack unique package set and attribute pairs. Only exact path overlap is known.' };
  }

  const attributes = { changed: 0, added: 0, removed: 0, unchanged: 0 };
  const sets = new Set(), affected = new Set(), items = [];
  const changed = new Set(), retained = new Set(), surviving = new Set();
  const caches = new Map();
  let unknownSelections = 0;
  function record(kind, { set, attr }, old, row) {
    sets.add(set);
    if (kind !== 'unchanged') affected.add(set);
    attributes[kind]++;
    if (row && !caches.has(row)) {
      const detail = describe(view, row);
      caches.set(row, detail.uncachedAtPlanning ? 'uncached' : detail.cachedAtPlanning ? 'cached' : 'unknown');
    }
    if (brief || (status === 'affected' ? kind === 'unchanged' : status !== 'all' && kind !== status)) return;
    const hit = caches.get(row) ?? null;
    if (cache && cache !== hit) return;
    if (q && ![set, attr, old?.drvPath, row?.drvPath].some(value => value?.toLowerCase().includes(q))) return;
    items.push({ set, attr, status: kind, cache: hit, before: old?.drvPath ?? null, after: row?.drvPath ?? null,
      consumers: (row || old).reverse.length });
  }
  await yieldTurn();
  packages.index.signal.throwIfAborted();
  for (const [key, entry] of after) {
    const previous = before.get(key);
    const old = previous?.row;
    const { row } = entry;
    const same = old?.drvPath === row.drvPath;
    const known = entry.outputs?.length && previous?.outputs?.length;
    if (same && !known) unknownSelections++;
    const unchanged = same && (!known || sameOutputs(previous.outputs, entry.outputs));
    const kind = !old ? 'added' : unchanged ? 'unchanged' : 'changed';
    if (old) { surviving.add(old); retained.add(row); }
    if (kind === 'changed') changed.add(row);
    record(kind, entry, old, row);
  }
  for (const [key, entry] of before) {
    if (!after.has(key)) record('removed', entry, entry.row, null);
  }

  // Assign each current derivation one bucket. When aliases split or merge,
  // any moved mapping takes precedence over unchanged and newly added ones.
  const hits = { cached: 0, uncached: 0, unknown: 0 };
  const addedCache = { ...hits };
  for (const [row, state] of caches) {
    if (changed.has(row)) hits[state]++;
    else if (!retained.has(row)) addedCache[state]++;
  }
  const total = view.catalog.roots;
  const summary = { total, changed: changed.size, unchanged: retained.size - changed.size,
    added: total - retained.size, removed: baseline.catalog.roots - surviving.size,
    ...hits, addedCache, sets: sets.size, affectedSets: affected.size, attributes, unknownSelections,
    downstream: downstream(view.catalog.rows, changed) };
  if (items.length > 4096) await yieldTurn();
  packages.index.signal.throwIfAborted();
  items.sort(compare);
  const page = items.slice(offset, offset + limit);
  for (const item of page) {
    if (item.status === 'changed' && item.before === item.after) {
      const key = JSON.stringify([item.set, item.attr]);
      item.selectorChanges = selectorChanges(before.get(key).outputs, after.get(key).outputs);
    }
  }
  return { complete: true, pending: false, unavailable: false, summary,
    offset, limit, matched: items.length, items: page };
}

// Check output is public on public repositories. Include only counts, never
// untrusted plan strings or store paths.
export function impactCheck(report) {
  if (!report?.complete) return null;
  const { total, changed, added, removed, unchanged, cached, uncached, unknown, addedCache,
    attributes, sets, affectedSets, downstream, unknownSelections } = report.summary;
  const cache = [`${uncached} uncached`, unknown && `${unknown} unknown`].filter(Boolean).join(', ');
  return {
    title: `${changed} changed${changed ? ' (' + cache + ')' : ''} · ${added} added · ${removed} removed · ${unchanged} unchanged roots`,
    summary: [
      `**${total} unique roots** in the current plan. Attribute changes span ${affectedSets} of ${sets} package sets.`,
      `| Roots | Cached at planning | Uncached | Unknown |\n| --- | ---: | ---: | ---: |\n| Changed | ${cached} | ${uncached} | ${unknown} |\n| Added | ${addedCache.cached} | ${addedCache.uncached} | ${addedCache.unknown} |`,
      changed > 1 && `${downstream} of ${changed} changed roots depend on another changed root through recorded inputs.`,
      `Matching by package set and attribute found ${attributes.changed} changed, ${attributes.added} added and ${attributes.removed} removed mappings. Aliases count once per root in the totals above.`,
      unknownSelections ? `Only derivation paths could be compared for ${unknownSelections} mappings with missing output selections.` : null,
    ].filter(Boolean).join('\n\n'),
  };
}
