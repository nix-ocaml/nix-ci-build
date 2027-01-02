import { setImmediate as yieldTurn } from 'node:timers/promises';
import { projectRun, status } from './project.mjs';
import { graphKey, PackageIndex, Recent } from './package-index.mjs';
import { graphQuery } from './graph.mjs';
import { impactQuery } from './impact.mjs';
import { HttpError } from './service.mjs';

const historyLimit = 10;
const edgeLimit = 500;
const empty = { rows: [], roots: 0, byPath: new Map() };
const compare = (a, b) => a < b ? -1 : a > b ? 1 : 0;
const byName = (a, b) => compare(a.name, b.name) || compare(a.system, b.system) || compare(a.drvPath, b.drvPath);

function projectedSource(store, runId, options) {
  const observations = new Map();
  const availability = new Map();
  const plannerInline = new Map();
  const plannerBlocks = new Set();
  let enriched = false;
  function readPlan(event) {
    const cache = event.labels?.rootCache;
    if (event.kind !== 'plan' || !cache || !/^[01,-]+$/.test(cache)) return;
    const entries = cache.split(',');
    if (event.derivationBlock && entries.length === event.derivationBlock.count)
      availability.set(event.derivationBlock.id, entries);
    else if (entries.length === event.derivations?.length)
      event.derivations.forEach((row, i) => availability.set(row.drvPath, entries[i]));
  }
  function observation(drvPath) {
    if (!observations.has(drvPath)) observations.set(drvPath, { drvPath, evidence: [], durationSeconds: null });
    return observations.get(drvPath);
  }
  // Project exactly the evidence shown on the timeline, including the choice
  // between a completed live invocation and a fallback report.
  const report = projectRun(store, runId, {
    ...options,
    onPackageEvent(event, job) {
      readPlan(event);
      // A worker can repeat a subset of the plan without its attributes or
      // cache information. Prefer the planner regardless of arrival order or
      // whether the smaller report was stored inline.
      if (event.kind === 'plan' && (event.labels?.rootCache || ['plan', 'planning', 'planner'].includes(job.kind))) {
        if (event.labels?.dictionaryVersion === '2') enriched = true;
        if (event.derivationBlock) plannerBlocks.add(event.derivationBlock.id);
        for (const row of event.derivations || []) plannerInline.set(row.drvPath, row);
      }
      for (const group of event.matrixJobs || []) {
        for (const path of group.roots || []) observation(path).system ||= group.system;
      }
      if (!event.drvPath || !['job', 'failure', 'activity_snapshot'].includes(event.kind)) return;
      const item = observation(event.drvPath);
      item.name ||= event.name;
      item.system ||= job.system;
      item.jobKey = job.key;
      if (event.attributes?.length) item.attributes = event.attributes;
      if (event.kind === 'activity_snapshot') {
        const seconds = Number(event.labels?.[event.activityType + 'Seconds']);
        if (seconds > 0 && Number.isFinite(seconds)) item.measured = { kind: event.activityType, seconds, jobKey: job.key };
        return;
      }
      // A root request can succeed via a substitute. Require actual build
      // activity before classifying it as a build or assigning a build time.
      item.status = event.kind === 'failure' ? 'failed' : event.status === 'cached' ? 'cached' : status(event.status);
    },
  });
  for (const row of report.activities) {
    if (!row.drvPath || !['build', 'download'].includes(row.kind)) continue;
    const item = observation(row.drvPath);
    if (!item.evidence.includes(row.kind)) item.evidence.push(row.kind);
    item.name ||= row.name;
    const built = row.kind === 'build' && row.status === 'success' && row.reportedStatus === 'built';
    const downloaded = row.kind === 'download' && row.status === 'success' && row.reportedStatus !== 'built';
    if (['failed', 'blocked', 'cancelled'].includes(item.status) && item.jobKey === row.jobKey) continue;
    if (item.status === 'built' && !built) continue;
    if (item.status === 'downloaded' && !built && !downloaded) continue;
    if (!built && !downloaded && ['cached', 'success'].includes(item.status)) continue;
    item.status = built ? 'built' : downloaded ? 'downloaded' : row.status;
    item.jobKey = row.jobKey;
    const measurement = item.measured;
    item.durationSeconds = measurement?.kind === row.kind && measurement.jobKey === row.jobKey
      ? measurement.seconds : row.durationSeconds;
  }
  const { run } = report;
  // Older live reporters cannot send selectors or set identities. Prefer a
  // normalized planner archive only when the underlying plan ID agrees. Block
  // boundaries can change between formats, so take the cache masks with it.
  let replacedBlocks;
  if ((!availability.size || !enriched) && run.planId) {
    for (const header of store.artifactHeaders(runId)) {
      const { kind, planId } = header.registration.job;
      if (kind !== 'planner' || planId !== run.planId) continue;
      const plans = store.artifactEvents(header).filter(event => event.kind === 'plan');
      if (!enriched && plans.some(event => event.labels?.dictionaryVersion === '2')) {
        replacedBlocks = new Set(plannerBlocks);
        plannerInline.clear();
        plannerBlocks.clear();
        for (const plan of plans) {
          if (plan.derivationBlock) plannerBlocks.add(plan.derivationBlock.id);
          for (const row of plan.derivations || []) plannerInline.set(row.drvPath, row);
        }
      }
      for (const event of plans) readPlan(event);
      if (replacedBlocks || (enriched && availability.size)) break;
    }
  }
  const extras = report.derivationBlocks.map(block => block.id).filter(id => !replacedBlocks?.has(id));
  const blocks = [...new Set([...plannerBlocks, ...extras])];
  const inline = [...plannerInline.values(), ...report.derivations.filter(item => !plannerInline.has(item.drvPath))];
  const plannerCount = plannerInline.size;
  return { key: graphKey(blocks, inline, plannerCount), blocks, inline, plannerCount, observations, availability, plan: run.planSummary,
    receiving: run.telemetryStatus === 'receiving', startedAt: run.startedAt };
}

function cacheEntry(view, row) {
  if (!row) return;
  return row.block == null ? view.availability.get(row.drvPath) : view.availability.get(view.blocks[row.block])?.[row.offset];
}

function describe(view, row) {
  const { drvPath } = row;
  const observed = view.observations.get(drvPath);
  const attributes = row.attributes?.length ? row.attributes : observed?.attributes || [];
  const entry = cacheEntry(view, row);
  const uncachedAtPlanning = !!entry?.includes('0');
  // Older plans only supplied totals. Infer a hit only if the whole
  // catalog of attributed roots is accounted for and every one was cached.
  const allCached = view.plan?.total > 0 && view.plan.cached === view.plan.total && view.catalog.roots === view.plan.total;
  const cachedAtPlanning = !uncachedAtPlanning && (entry ? entry.includes('1') : allCached && !!row.attributes?.length);
  const pending = view.receiving && (observed || attributes.length);
  return {
    drvPath,
    name: row.name || observed?.name || drvPath.split('/').at(-1),
    attributes,
    identities: row.identities,
    system: row.system || observed?.system || null,
    cachedAtPlanning, uncachedAtPlanning,
    status: observed?.status || (cachedAtPlanning ? 'cached' : uncachedAtPlanning ? 'uncached' : pending ? 'planned' : 'unknown'),
    jobKey: observed?.jobKey || null,
    durationSeconds: observed?.durationSeconds ?? null,
    evidence: observed?.evidence || [],
  };
}

function* packages(view) {
  for (const row of view.catalog.rows) yield describe(view, row);
  // Interrupted reports and worker-only archives may lack the plan.
  for (const [path, row] of view.observations) if (!view.catalog.byPath.has(path)) yield describe(view, row);
}

function getPackage(view, path) {
  const row = view.catalog.byPath.get(path) || view.observations.get(path);
  return row ? describe(view, row) : null;
}

function integer(query, key, fallback, min, max) {
  if (!query.has(key)) return fallback;
  const value = query.get(key);
  if (!/^\d+$/.test(value) || Number(value) < min || Number(value) > max) throw new HttpError(400, 'Invalid package page');
  return Number(value);
}

function list(view, query) {
  const offset = integer(query, 'offset', 0, 0, Number.MAX_SAFE_INTEGER);
  const limit = integer(query, 'limit', 50, 1, 100);
  const q = (query.get('q') || '').trim().toLowerCase();
  if (q.length > 2048) throw new HttpError(400, 'Package query too long');
  const system = query.get('system');
  const state = query.get('status');
  const systems = new Set(), statuses = new Set();
  const items = [];
  let total = 0;
  for (const item of packages(view)) {
    total++;
    if (item.system) systems.add(item.system);
    statuses.add(item.status);
    if (item.uncachedAtPlanning) statuses.add('uncached');
    if (system && item.system !== system) continue;
    if (state === 'uncached' ? !item.uncachedAtPlanning : state && item.status !== state) continue;
    if (q && ![item.drvPath, item.name, ...item.attributes, ...(item.identities || []).map(id => id.set)].some(text => text.toLowerCase().includes(q))) continue;
    items.push(item);
  }
  items.sort(query.get('sort') === 'duration' ?
    (a, b) => (b.durationSeconds ?? -1) - (a.durationSeconds ?? -1) || byName(a, b) : byName);
  return { total, matched: items.length, systems: [...systems].sort(), statuses: [...statuses].sort(),
    offset, limit, items: items.slice(offset, offset + limit), pending: view.pending, unavailable: view.unavailable };
}

// Build lookup tables at most once per query, including recursive graph
// comparisons. A duplicate key is ambiguous even when names look similar.
function matches(view) {
  if (view.matches) return view.matches;
  const names = new Map(), attrs = new Map(), identities = new Map();
  function add(map, key, path) {
    if (!map.has(key)) map.set(key, path);
    else if (map.get(key) !== path) map.set(key, null);
  }
  for (const item of packages(view)) {
    for (const { set, attr } of item.identities || []) add(identities, identityKey(set, attr), item.drvPath);
    if (!item.system) continue;
    add(names, identityKey(item.system, item.name), item.drvPath);
    for (const attr of item.attributes) add(attrs, identityKey(item.system, attr), item.drvPath);
  }
  return view.matches = { names, attrs, identities };
}

const identityKey = (set, attr) => JSON.stringify([set, attr]);
function sameIdentity(previous, current) {
  if (!previous || !current.identities?.length) return false;
  const existing = new Set(previous.identities?.map(({ set, attr }) => identityKey(set, attr)));
  return current.identities.every(({ set, attr }) => existing.has(identityKey(set, attr)));
}

function match(view, current) {
  const same = getPackage(view, current.drvPath);
  const result = (match, path) => ({ match, package: path ? getPackage(view, path) : null });
  if (view.pending || view.unavailable) return same ? { match: 'path', package: same } : result('missing');
  if (current.identities?.length) {
    if (sameIdentity(same, current)) return { match: 'path', package: same };
    const { identities } = matches(view);
    if (identities.size) {
      const keys = current.identities.map(({ set, attr }) => identityKey(set, attr));
      const paths = new Set(keys.filter(key => identities.has(key)).map(key => identities.get(key)));
      if (!paths.size) return result('missing');
      if (paths.size !== 1 || paths.has(null)) return result('ambiguous');
      const [path] = paths;
      return result(path === current.drvPath ? 'path' : 'identity', path);
    }
  }
  if (same) return { match: 'path', package: same };
  if (current.system) {
    const { names, attrs } = matches(view);
    const name = names.get(identityKey(current.system, current.name));
    if (name) return result('name', name);
    const paths = new Set((current.attributes || []).map(attr => attrs.get(identityKey(current.system, attr))).filter(path => path !== undefined));
    if (paths.size === 1 && !paths.has(null)) return result('attribute', [...paths][0]);
    if (paths.size || name === null) return result('ambiguous');
  }
  return result('missing');
}

function previousRuns(store, run, allowed) {
  if (!run.workflow) return [];
  // Discovery can backfill older runs after the current one. Match the run
  // picker using workflow start or the earliest reported invocation.
  function start(candidate) {
    if (candidate.startedAtMs != null) return candidate.startedAtMs;
    const summary = store.completedSummaries.get(candidate.id) || projectRun(store, candidate.id, { summary: true }).run;
    return summary.startedAt == null ? summary.github?.createdAt : summary.startedAt * 1000;
  }
  const current = start(run);
  return store.listRuns()
    .filter(other => allowed(other) && other.id !== run.id && other.workflow === run.workflow
      && (run.repositoryId || other.repositoryId ? run.repositoryId === other.repositoryId : run.repository === other.repository))
    .map(other => ({ ...other, startedAtMs: start(other) }))
    .filter(other => run.runId === other.runId ? other.runAttempt < run.runAttempt
      : other.startedAtMs != null && current != null && other.startedAtMs < current)
    .sort((a, b) => b.startedAtMs - a.startedAtMs || b.runAttempt - a.runAttempt);
}

function summary(run, view) {
  return { id: run.id, repository: run.repository, workflow: run.workflow, githubRunId: run.runId,
    runAttempt: run.runAttempt, startedAt: run.startedAtMs == null ? view.startedAt : run.startedAtMs / 1000,
    branch: run.branch || null, commitSha: run.headSha || run.sha || null, title: run.title || null };
}

export class Packages {
  constructor(store, { remote, signal, now, staleAfterMs }) {
    this.store = store;
    this.now = now;
    this.staleAfterMs = staleAfterMs;
    this.index = new PackageIndex(store, remote, signal);
    this.sources = new Recent(16 * 1024 * 1024);
    // Invocation and event IDs, plus append-only artifact row IDs, distinguish
    // late evidence even when multiple commits share the same millisecond.
    this.generation = store.db.prepare(`SELECT
      (SELECT max(rowid) FROM invocations WHERE run_key = ?) AS invocation,
      (SELECT max((SELECT max(id) FROM events WHERE invocation_id = i.id AND json_extract(event, '$.kind') <> 'log_chunk'))
        FROM invocations i WHERE i.run_key = ?) AS event,
      (SELECT max(rowid) FROM artifact_reports WHERE run_key = ?) AS artifact`);
  }

  view(run, historyPath) {
    const { id, updatedAtMs } = run;
    const generation = JSON.stringify([updatedAtMs, this.generation.get(id, id, id)]);
    const now = this.now();
    let source = this.sources.get(id);
    if (!source || source.generation !== generation || (source.receiving && now - source.now >= 5000)) {
      source = projectedSource(this.store, id, { now, staleAfterMs: this.staleAfterMs });
      Object.assign(source, { generation, now });
      const size = Buffer.byteLength(JSON.stringify([source.inline, source.blocks, [...source.observations.values()], [...source.availability]]));
      this.sources.set(id, source, 1024 + 2 * size + 256 * source.observations.size);
    }
    return { ...source, catalog: empty, pending: false, unavailable: false, ...this.index.lookup(source, historyPath) };
  }

  async detail(view, item) {
    const row = view.catalog.byPath.get(item.drvPath);
    let definition;
    if (row) {
      try { definition = await this.index.definition(view, row); }
      catch { view.unavailable = true; }
    }
    const reverse = row?.reverse || [];
    const inputs = [];
    let inputCount = 0;
    for (const path of new Set(definition?.dependencies || [])) {
      const input = getPackage(view, path);
      if (!input) continue;
      if (++inputCount <= edgeLimit) inputs.push(input);
    }
    const entry = cacheEntry(view, row);
    const missingOutputs = definition?.outputs?.filter((_, i) => entry?.[i] === '0');
    return { ...item, outputNames: definition?.outputNames, inputOutputs: definition?.inputOutputs,
      identities: definition?.identities || item.identities, hasMetadata: !!definition, missingOutputs, outputs: definition?.outputs, dependencies: definition?.dependencies,
      reverseDependencies: reverse.slice(0, edgeLimit).map(i => view.catalog.rows[i].drvPath),
      reverseDependencyCount: reverse.length, inputs, inputCount,
      truncated: reverse.length > edgeLimit || inputCount > edgeLimit };
  }

  async query(run, query, repositoryIds) {
    const allowed = candidate => candidate && (!repositoryIds || repositoryIds.has(String(candidate.repositoryId)));
    if (!allowed(run)) throw new HttpError(404, 'Run not found');
    if (query.has('packages')) return list(this.view(run), query);
    const path = query.get('graph') || query.get('package');
    if (!query.has('impact') && (!path || path.length > 2048)) throw new HttpError(400, 'Invalid package path');
    const recent = previousRuns(this.store, run, allowed);
    const baseline = query.has('baseline') && this.store.resolveRunId(query.get('baseline'));
    const selected = baseline && recent.find(other => other.id === baseline);
    if (query.has('baseline') && !selected) throw new HttpError(404, 'Run not found');

    const view = this.view(run);
    if (query.has('impact')) return impactQuery(this, view, query, selected && this.view(selected), describe);
    const current = getPackage(view, path);
    if (query.has('graph')) return graphQuery(this, view, current, query, selected && this.view(selected), match);
    const result = { graphRevision: view.key, package: current && await this.detail(view, current), baseline: null, history: [],
      historyTruncated: false, pending: view.pending, unavailable: view.unavailable };
    if (!current || !run.workflow) return result;

    result.historyTruncated = recent.length > historyLimit;
    const history = recent.slice(0, historyLimit);
    const candidates = selected ? [selected, ...history.filter(other => other.id !== selected.id)] : history;
    const entries = new Map();
    for (const other of candidates) {
      await yieldTurn();
      this.index.signal.throwIfAborted();
      const needDetails = selected ? selected.id === other.id : !result.baseline;
      let previous = this.view(other, needDetails ? null : path);
      // Unchanged paths need just their own page. A moved alias needs the
      // full dictionary to distinguish renames, removals and splits.
      if (previous.partial && current.identities?.length && !sameIdentity(previous.catalog.byPath.get(path), current))
        previous = this.view(other);
      const entry = { run: summary(other, previous), ...match(previous, current),
        pending: previous.pending, unavailable: previous.unavailable };
      entries.set(other.id, entry);
      if (needDetails && (selected || entry.package)) {
        const detail = entry.package && await this.detail(previous, entry.package);
        result.baseline = { ...entry, graphRevision: previous.key, package: detail, unavailable: previous.unavailable };
      }
      result.pending ||= previous.pending;
      result.unavailable ||= previous.unavailable;
    }
    result.history = history.map(other => entries.get(other.id));
    return result;
  }
}
