import { createHash } from 'node:crypto';
import { normalizeEvent, normalizeManifest, normalizeSnapshot, sharedPlanId } from './normalize.mjs';
import { normalizeEvent as validateEvent, normalizeRegistration, runKey } from './store.mjs';

// Only read the builder's structured evidence. Never unpack a repository's
// archive to disk or interpret paths, logs or HTML from the archive.
export const maxArchiveBytes = 64 * 1024 * 1024;
const maxEvidenceBytes = 96 * 1024 * 1024;
const workerFile =
  /^(reports\/(?:[a-zA-Z0-9_-]+\/)?)(execution\.json|workflow-job\.json|results\.json|events\.jsonl|execution-events\.jsonl)$/;
const planFile = /^plan\/(planning|execution-plan|workflow-job|bootstrap)\.json$/;
const ms = (value) => (Number.isFinite(value) && value > 0 ? Math.round(value * 1000) : undefined);

async function bytes(stream, limit) {
  const chunks = [];
  let size = 0;
  for await (const chunk of stream) {
    size += chunk.length;
    if (size > limit) throw new Error('Report exceeds size limit');
    chunks.push(chunk);
  }
  return Buffer.concat(chunks, size);
}

export async function downloadReport({ api, repository, id, bearer, signal, fetchImpl }) {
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
  if (!response.ok || !response.body || Number(response.headers.get('content-length')) > maxArchiveBytes)
    throw new Error('Archive download failed');
  return bytes(response.body, maxArchiveBytes);
}

async function files(buffer, prefix) {
  if (buffer.length > maxArchiveBytes) throw new Error('Report exceeds size limit');
  const { default: yauzl } = await import('yauzl');
  const zip = await yauzl.fromBufferPromise(buffer, { strictFileNames: true });
  const result = new Map();
  let remaining = maxEvidenceBytes;
  try {
    if (zip.entryCount > 100000) throw new Error('Too many files');
    for await (const entry of zip.eachEntry()) {
      const name = prefix + entry.fileName;
      if (!planFile.test(name) && !workerFile.test(name)) continue;
      if (result.has(name)) throw new Error('Duplicate report file');
      if (entry.uncompressedSize > remaining) throw new Error('Report exceeds size limit');
      const data = await bytes(await zip.openReadStreamPromise(entry), remaining);
      remaining -= data.length;
      result.set(name, data.toString('utf8'));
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
export async function importReport(buffer, run, jobs, { kind = 'report', planner, groupId } = {}) {
  const entries = await files(buffer, kind === 'plan' ? 'plan/' : kind === 'worker' ? 'reports/' : '');
  const json = (path) => {
    const text = entries.get(path);
    if (text === undefined) return null;
    entries.delete(path);
    return JSON.parse(text);
  };
  const manifest = json('plan/execution-plan.json');
  const planning = json('plan/planning.json');
  if (
    kind === 'worker'
      ? !planner
      : manifest?.version !== 1 || !Array.isArray(manifest.plan?.groups) || !planning || !manifest.graph
  )
    throw new Error('Missing plan');
  const planId = planner?.registration.job.planId || sharedPlanId(manifest);
  const sameRun = (value) =>
    typeof value === 'string' && value.toLowerCase() === `github:${run.repository.toLowerCase()}:${run.runId}`;
  const bootstrap = json('plan/bootstrap.json');
  if (bootstrap?.runId && !sameRun(bootstrap.runId)) throw new Error('Wrong run');
  const definitions = planner
    ? planner.events.flatMap((event) => event.matrixJobs || []).map((job) => ({ ...job, needs: job.dependencies }))
    : manifest.plan.groups;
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
    ].map((event, i) => validateEvent({ ...event, sequence: i + 1 }));
    totalEvents += events.length;
    if (totalEvents > 200000) throw new Error('Too many events');
    reports.push({ registration, events });
  }
  // A "rerun failed jobs" can reuse a plan and successful worker reports.
  // Keep prior attempts out of the new attempt's measured work.
  const samePlanAttempt = !bootstrap?.attemptId || String(bootstrap.attemptId) === String(run.runAttempt);
  if (samePlanAttempt && !planner)
    append('plan/', planning, null, normalizeManifest(manifest, { now: ms(planning.finishedAt), planId }));
  if (kind === 'dictionary') return reports;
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
  return reports;
}
