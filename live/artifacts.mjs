import { createHash } from 'node:crypto';
import { createWriteStream } from 'node:fs';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { normalizeEvent, normalizeSnapshot } from './normalize.mjs';
import { planEvents, readPlan } from './plan-import.mjs';
import { normalizeEvent as validateEvent, normalizeRegistration, runKey } from './store.mjs';

// Only read the builder's structured evidence. Never unpack a repository's
// archive to disk or interpret paths, logs or HTML from the archive.
export const maxArchiveBytes = 64 * 1024 * 1024;
const maxEvidenceBytes = 96 * 1024 * 1024;
const workerFile =
  /^(reports\/(?:[a-zA-Z0-9_-]+\/)?)(execution\.json|workflow-job\.json|results\.json|events\.jsonl|execution-events\.jsonl)$/;
const planFile = /^plan\/(planning|execution-plan|workflow-job|bootstrap)\.json$/;
const ms = (value) => (Number.isFinite(value) && value > 0 ? Math.round(value * 1000) : undefined);

async function* limited(stream, limit) {
  let size = 0;
  for await (const chunk of stream) {
    size += chunk.length;
    if (size > limit) throw new Error('Report exceeds size limit');
    yield chunk;
  }
}

// ZIP central directories require seeking. Keep a private, short-lived copy
// of the compressed archive instead of buffering and cloning it into a worker.
export async function withDownloadedReport({ api, repository, id, bearer, signal, fetchImpl }, consume) {
  if (!/^[1-9]\d*$/.test(String(id))) throw new Error('Invalid artifact ID');
  const options = {
    signal,
    redirect: 'manual',
    headers: {
      authorization: `Bearer ${bearer}`,
      accept: 'application/vnd.github+json',
      'user-agent': 'nix-ci-build-live',
    },
  };
  const redirect = await fetchImpl(`${api}/repos/${repository}/actions/artifacts/${id}/zip`, options);
  if (redirect.status !== 302) throw new Error('Archive unavailable');
  const url = new URL(redirect.headers.get('location'));
  if (url.protocol !== 'https:' || url.username || url.password) throw new Error('Invalid download redirect');
  // Only GitHub's API receives the installation token.
  const response = await fetchImpl(url.href, { redirect: 'error', signal });
  if (!response.ok || !response.body || Number(response.headers.get('content-length')) > maxArchiveBytes) {
    await response.body?.cancel();
    throw new Error('Archive download failed');
  }
  const directory = await mkdtemp(join(tmpdir(), 'nix-ci-evidence-'));
  try {
    const archive = join(directory, 'report.zip');
    await pipeline(limited(response.body, maxArchiveBytes), createWriteStream(archive, { flags: 'wx', mode: 0o600 }), { signal });
    return await consume(archive);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

// A combined archive repeats the planner's manifest. Reuse only a verified
// plan from this run and only after reading and hashing the entire member.
// A different or older archive can always be decoded independently.
async function manifest(open, previous, remember, signal) {
  if (previous?.planDigest) {
    const hash = createHash('sha256');
    for await (const chunk of await open()) hash.update(chunk);
    if (hash.digest('hex') === previous.planDigest) return { previous };
  }
  if (!remember) return readPlan(await open(), signal);
  const hash = createHash('sha256');
  async function* capture() {
    for await (const chunk of await open()) {
      hash.update(chunk);
      yield chunk;
    }
  }
  const plan = await readPlan(capture(), signal);
  return { ...plan, digest: hash.digest('hex') };
}

async function files(archive, kind, previous, signal) {
  const prefix = kind === 'plan' ? 'plan/' : kind === 'worker' ? 'reports/' : '';
  if (Buffer.isBuffer(archive) && archive.length > maxArchiveBytes) throw new Error('Report exceeds size limit');
  const { default: yauzl } = await import('yauzl');
  const options = { strictFileNames: true };
  const zip = Buffer.isBuffer(archive)
    ? await yauzl.fromBufferPromise(archive, options)
    : await yauzl.openPromise(archive, options);
  const result = new Map();
  let remaining = maxEvidenceBytes;
  try {
    if (zip.entryCount > 100000) throw new Error('Too many files');
    for await (const entry of zip.eachEntry()) {
      signal?.throwIfAborted();
      const name = prefix + entry.fileName;
      if (!planFile.test(name) && !workerFile.test(name)) continue;
      if (result.has(name)) throw new Error('Duplicate report file');
      if (entry.uncompressedSize > remaining) throw new Error('Report exceeds size limit');
      // yauzl validates the actual uncompressed size against the entry.
      const open = async () => limited(await zip.openReadStreamPromise(entry), entry.uncompressedSize);
      const value = name === 'plan/execution-plan.json'
        ? await manifest(open, previous, kind === 'plan', signal)
        : Buffer.concat(await Array.fromAsync(await open())).toString('utf8');
      remaining -= entry.uncompressedSize;
      result.set(name, value);
    }
  } finally {
    zip.close();
  }
  return result;
}

export function matchJob(jobs, { checkRunId, name, system }) {
  if (checkRunId) return jobs.find((j) => j.checkRunId === String(checkRunId));
  // Older reports predate job.check_run_id. Ambiguity must stay visible.
  const matching = jobs.filter((job) => job.name === name || job.name.endsWith(' / ' + name));
  const candidates =
    matching.length > 1 && system ? matching.filter((job) => job.name.includes(system + ' / ')) : matching;
  return candidates.length === 1 ? candidates[0] : undefined;
}

export function workerName(group) {
  return (group.kind === 'shared' ? 'Prerequisites' : 'Packages') + ' / ' + group.consumers.join(', ');
}

// Read a plan, worker, or combined artifact in the context of the authenticated API response.
// Registrations, job URLs and conclusions are never taken from archive metadata.
export async function importReport(archive, run, jobs, { kind = 'report', planner, groupId, previous, signal } = {}) {
  // A matching payload alone does not authorize reusing evidence from
  // another repository, workflow run or rerun.
  if (previous && runKey(previous.registration.run) !== runKey(run)) previous = undefined;
  const entries = await files(archive, kind, previous, signal);
  const json = (path) => {
    const text = entries.get(path);
    if (text === undefined) return null;
    entries.delete(path);
    return JSON.parse(text);
  };
  const plan = entries.get('plan/execution-plan.json');
  const planning = json('plan/planning.json');
  if (kind === 'worker' ? !planner : !plan || !planning) throw new Error('Missing plan');
  const existing = planner || plan?.previous;
  const planId = existing?.registration.job.planId || plan.planId;
  const sameRun = (value) =>
    typeof value === 'string' && value.toLowerCase() === `github:${run.repository.toLowerCase()}:${run.runId}`;
  const bootstrap = json('plan/bootstrap.json');
  if (bootstrap?.runId && !sameRun(bootstrap.runId)) throw new Error('Wrong run');
  const definitions = existing
    ? existing.events.flatMap((event) => event.matrixJobs || []).map((job) => ({ ...job, needs: job.dependencies }))
    : plan.groups;
  const groups = new Map(definitions.map((group) => [group.id, group]));
  if (groups.size !== definitions.length || groups.size > 1024) throw new Error('Invalid plan groups');
  const reports = [];
  let totalEvents = 0;
  function append(path, report, group, items) {
    const info = json(path + 'workflow-job.json');
    const startedAtMs = ms(report.startedAt),
      finishedAtMs = ms(report.finishedAt);
    if (!startedAtMs || !finishedAtMs || startedAtMs > finishedAtMs) throw new Error('Invalid report time');
    if (
      info &&
      (!sameRun(info.runId) ||
        (run.repositoryId && info.repositoryId !== run.repositoryId) ||
        (info.groupId || '') !== (group?.id || '') ||
        String(info.attemptId) !== String(report.attemptId ?? bootstrap?.attemptId))
    )
      throw new Error('Wrong job identity');
    const name = group ? workerName(group) : 'Plan package sets';
    const job = matchJob(jobs, { name, system: group?.system, checkRunId: info?.checkRunId });
    if (info?.checkRunId && !job) throw new Error('Unrecognized job');
    const invocationId =
      'artifact:' +
      createHash('sha256')
        .update(JSON.stringify([runKey(run), planId, job?.checkRunId, group?.id]))
        .digest('hex');
    const registration = normalizeRegistration({
      invocationId,
      run,
      job: {
        jobId: group?.id || 'plan',
        groupId: group?.id,
        name,
        kind: group?.kind || 'planner',
        system: group?.system || bootstrap?.system,
        jobAttempt: run.runAttempt,
        startedAtMs,
        dependencies: group?.needs,
        planId,
        githubJobUrl: job?.url,
        checkRunId: job?.checkRunId,
        matrix: info?.matrix,
      },
    });
    const events = [
      { kind: 'invocation_start', occurredAtMs: startedAtMs },
      ...items,
      { kind: 'invocation_finish', occurredAtMs: finishedAtMs, terminal: true, status: report.status },
    ].map((event, i) => {
      const record = validateEvent({ ...event, sequence: i + 1 });
      // References are created by the importer. A worker report cannot
      // supply a digest to read arbitrary graph blocks.
      if (!group && event.derivationBlock) record.derivationBlock = event.derivationBlock;
      return record;
    });
    totalEvents += events.length;
    if (totalEvents > 200000) throw new Error('Too many events');
    reports.push({ registration, events });
  }
  // A "rerun failed jobs" can reuse a plan and successful worker reports.
  // Keep prior attempts out of the new attempt's measured work.
  const samePlanAttempt = !bootstrap?.attemptId || String(bootstrap.attemptId) === String(run.runAttempt);
  const blocks = samePlanAttempt && !existing ? plan.blocks : new Map();
  if (samePlanAttempt && !planner) {
    const time = ms(planning.finishedAt);
    const items = plan.previous
      ? plan.previous.events.slice(1, -1).map(event => ({ ...event, occurredAtMs: time }))
      : planEvents(plan, time);
    append('plan/', planning, null, items);
    if (plan.digest) reports[0].planDigest = plan.digest;
  }
  if (kind === 'dictionary') return { reports, blocks };
  const seen = new Set();
  for (const key of entries.keys()) {
    const match = workerFile.exec(key);
    if (!match || match[2] !== 'execution.json') continue;
    const path = match[1],
      report = json(key);
    if (String(report.attemptId) !== String(run.runAttempt)) continue;
    const group = groups.get(report.groupId);
    if (
      !group ||
      (groupId && groupId !== group.id) ||
      !sameRun(report.runId) ||
      report.planId !== planId ||
      seen.has(group.id)
    )
      throw new Error('Inconsistent worker report');
    seen.add(group.id);
    const events = [];
    for (const source of ['execution-events.jsonl', 'events.jsonl']) {
      const data = entries.get(path + source) || '';
      let sequence = 0;
      for (const line of data.split('\n')) {
        if (!line) continue;
        const raw = JSON.parse(line);
        if (raw.groupId && raw.groupId !== group.id) throw new Error('Inconsistent event group');
        if (raw.type === 'invocation_start' || raw.type === 'invocation_finish') continue;
        events.push(...normalizeEvent(raw, { source, sequence: ++sequence, now: ms(report.finishedAt) }));
        if (events.length > 150000) throw new Error('Too many worker events');
      }
    }
    const results = json(path + 'results.json');
    if (results) events.push(...normalizeSnapshot(results, { now: ms(report.finishedAt) }));
    append(path, report, group, events);
  }
  return { reports, blocks };
}
