import { matchJob, workerName } from './artifacts.mjs';

const TERMINAL = new Set(['success', 'failed', 'cancelled', 'blocked', 'incomplete']);
const seconds = value => typeof value === 'number' && Number.isFinite(value) ? value / 1000 : null;
const max = values => values.filter(value => value !== null && value !== undefined).reduce((a, b) => Math.max(a, b), 0) || null;
const min = values => {
  const present = values.filter(value => value !== null && value !== undefined);
  return present.length ? Math.min(...present) : null;
};
const duration = (start, finish) => start !== null && finish !== null && finish >= start ? finish - start : null;

export function status(value) {
  switch (value) {
    case 'success': case 'succeeded': case 'built': case 'cached': case 'downloaded': case 'uploaded': case 'imported': return 'success';
    case 'failed': case 'failure': case 'timed_out': case 'action_required': return 'failed';
    case 'cancelled': case 'canceled': return 'cancelled';
    case 'interrupted': case 'incomplete': return 'incomplete';
    case 'blocked': return 'blocked';
    case 'planned': return 'planned';
    case 'queued': case 'pending': case 'waiting': case 'requested': return 'queued';
    case 'running': case 'active': case 'in_progress': case 'building': case 'downloading': case 'uploading': return 'running';
    default: return 'unknown';
  }
}

function githubStatus(value) {
  if (!value) return null;
  if (value.status === 'completed') {
    if (value.conclusion === 'skipped') return 'skipped';
    if (value.conclusion === 'neutral') return 'neutral';
    return status(value.conclusion);
  }
  return status(value.status);
}

function evidenceStatus(jobs) {
  const values = jobs.map(job => job.status);
  if (!values.length) return 'unknown';
  if (values.includes('failed')) return 'failed';
  if (values.includes('cancelled')) return 'cancelled';
  if (values.includes('running')) return 'running';
  if (values.includes('stale')) return 'stale';
  if (values.includes('incomplete') || values.includes('unknown')) return 'incomplete';
  if (values.includes('queued')) return 'queued';
  if (values.includes('planned')) return 'planned';
  if (values.includes('blocked')) return 'blocked';
  return values.every(value => value === 'success') ? 'success' : 'unknown';
}

function activityType(event) {
  const type = event.activityType || event.labels?.kind || '';
  if (/download|substitut|fetch/.test(type)) return 'download';
  if (/upload|publish/.test(type)) return 'upload';
  if (/cache.*import|cache_reuse/.test(type)) return 'import';
  if (/wait/.test(type)) return 'wait';
  if (/request/.test(type)) return 'request';
  if (/build|derivation/.test(type) || event.drvPath) return 'build';
  return type || 'activity';
}

function scope(event) {
  return [event.streamId, event.labels?.sourceStream, event.labels?.groupId, event.labels?.attemptId].filter(Boolean).join(':');
}

function newJob(invocation) {
  const metadata = invocation.job;
  return {
    id: metadata.groupId || metadata.jobId,
    key: invocation.invocationId,
    invocationId: invocation.invocationId,
    source: invocation.source || 'live',
    attemptId: String(metadata.jobAttempt || 1),
    name: metadata.name || metadata.logicalJob || metadata.groupId || metadata.jobId,
    logicalJob: metadata.logicalJob || metadata.jobId,
    groupId: metadata.groupId || null,
    kind: metadata.kind || 'job',
    system: metadata.system || null,
    matrix: metadata.matrix || {},
    needs: metadata.dependencies || [],
    planId: metadata.planId || null,
    status: 'unknown', reportedStatus: 'unknown', statusReason: 'No invocation start or terminal event received',
    stale: false, terminal: false,
    plannedAt: null, queuedAt: null,
    startedAt: seconds(metadata.startedAtMs), finishedAt: null,
    lastEventAt: null, heartbeatAt: null, durationSeconds: null,
    registeredAt: seconds(invocation.registeredAtMs),
    phases: [], metrics: { built: null, cached: null, actualBuilds: null, actualDownloads: null, downloads: null, imports: null, uploads: null },
    progress: null,
    url: metadata.githubJobUrl || null,
    checkRunId: metadata.checkRunId || null,
    github: null, githubStatus: null,
  };
}

// Resolve overlap at read time. A complete live stream wins, and a report
// can fill a gap without changing the stream when a delayed batch arrives.
function evidence(store, runId, summary) {
  const invocations = store.invocations(runId);
  let events = store.events(runId, { summary });
  const terminal = new Set(events.filter(e => e.kind === 'invocation_finish' && e.terminal).map(e => e.invocationId));
  const replaced = new Set();
  const recovered = [];
  for (const report of store.artifactHeaders(runId)) {
    const { registration } = report;
    const { job } = registration;
    const matches = invocations.filter(({ job: active }) => {
      if (job.checkRunId && active.checkRunId) return job.checkRunId === active.checkRunId;
      if (job.planId && active.planId && job.planId !== active.planId) return false;
      return job.groupId ? job.groupId === active.groupId : active.kind === 'planner';
    });
    if (matches.length > 1) continue;
    const [existing] = matches;
    if (existing && (terminal.has(existing.invocationId) || existing.source === 'artifact')) continue;
    const invocationId = existing?.invocationId || registration.invocationId;
    const record = { ...registration, invocationId, registeredAtMs: job.startedAtMs, source: 'artifact' };
    if (existing) {
      replaced.add(invocationId);
      invocations[invocations.indexOf(existing)] = record;
    } else invocations.push(record);
    const archive = summary ? report.events : store.artifactEvents(report);
    for (const event of archive) recovered.push({ ...event, invocationId, streamId: 'artifact', receivedAtMs: event.occurredAtMs });
  }
  if (replaced.size) events = events.filter(event => !replaced.has(event.invocationId));
  return { invocations, events: events.concat(recovered) };
}

/** Rebuild projections from committed facts. Clock-based liveness is never a terminal outcome. */
export function projectRun(store, runId, { now = Date.now(), staleAfterMs = 90_000, summary = false, onPackageEvent } = {}) {
  const metadata = store.run(runId);
  if (!metadata) return null;
  runId = metadata.id;
  const { invocations, events } = evidence(store, runId, summary);
  let planSummary = null;
  const github = store.github(runId);
  // GitHub sometimes echoes created_at as started_at before the runner
  // accepts a queued job. Keep that time in the queue until dispatch.
  if (github?.jobs) github.jobs = github.jobs.map(job =>
    ['queued', 'waiting', 'pending', 'requested'].includes(job.status) ? { ...job, startedAt: null } : job);
  const diagnostics = [];
  const jobs = new Map(invocations.map(invocation => [invocation.invocationId, newJob(invocation)]));
  const activityRows = [];
  // History can project several worker reports for a single request. Avoid
  // rescanning every activity on each snapshot, phase and terminal event.
  const byDerivation = new Map();
  const byJob = new Map();
  function index(map, key, row) {
    if (!map.has(key)) map.set(key, []);
    map.get(key).push(row);
  }
  const active = new Map();
  const latest = new Map();
  const plans = new Map();
  const derivations = new Map();
  const derivationBlocks = new Map();
  const states = new Map();
  const snapshots = new Map();
  const lastReceived = new Map();
  const recovered = new Set();

  function sameActivity(row, event, kind) {
    const job = jobs.get(event.invocationId);
    return row.jobKey === job.key && row.drvPath === event.drvPath && row.streamId === event.streamId
      && row.groupId === (event.labels?.groupId || job.groupId)
      && row.sourceAttemptId === (event.labels?.attemptId || null)
      && (!kind || row.kind === kind);
  }

  function entityKey(event, kind) {
    return `${event.invocationId}:${scope(event)}:${kind}:${event.entityId || event.drvPath || event.outputPath || event.phase || event.name || kind}`;
  }

  function activity(event, kind, start) {
    const job = jobs.get(event.invocationId);
    const base = entityKey(event, kind);
    let row = active.get(base);
    if (start && event.drvPath) {
      // Polling results and tailing events are independent. The snapshot can
      // arrive first; an exact source start time identifies that same activity.
      const startedAt = seconds(event.startedAtMs ?? event.occurredAtMs);
      const recovery = byDerivation.get(event.drvPath)?.find(candidate => recovered.has(candidate) && sameActivity(candidate, event, kind) && candidate.startedAt === startedAt);
      if (recovery) { row = recovery; recovered.delete(row); }
      else row = null;
    } else if (start) row = null;
    if (!row) {
      row = {
        id: `${base}:${event.sequence}`,
        jobId: job.id, jobKey: job.key, attemptId: job.attemptId,
        groupId: event.labels?.groupId || job.groupId,
        sourceAttemptId: event.labels?.attemptId || null,
        kind,
        name: event.name || event.phase || derivations.get(event.drvPath)?.name || event.drvPath?.split('/').at(-1) || kind,
        phase: event.phase || null, status: 'unknown', reportedStatus: event.status || null,
        startedAt: seconds(event.startedAtMs) ?? (start ? seconds(event.occurredAtMs) : null),
        finishedAt: null, durationSeconds: null,
        drvPath: event.drvPath || null, outputPath: event.outputPath || null,
        progress: null, parentId: event.parentId || null, open: true,
        streamId: event.streamId,
      };
      activityRows.push(row);
      if (row.drvPath) index(byDerivation, row.drvPath, row);
      index(byJob, row.jobKey, row);
      latest.set(base, row);
      if (kind === 'phase') job.phases.push(row);
    }
    if (start) active.set(base, row);
    return { row, base };
  }

  function stop(event, kind, authoritative = false) {
    const base = entityKey(event, kind);
    const found = active.get(base) || latest.get(base);
    const row = found || activity(event, kind, false).row;
    row.startedAt = seconds(event.startedAtMs) ?? row.startedAt;
    row.finishedAt = seconds(event.finishedAtMs) ?? seconds(event.occurredAtMs);
    row.durationSeconds = event.durationSeconds ?? duration(row.startedAt, row.finishedAt);
    const next = status(event.status || event.result);
    // Nix activity_stop only means inactivity. A later snapshot supplies the result.
    if (authoritative || next !== 'unknown' || row.status === 'running') {
      row.reportedStatus = event.status || event.result || row.reportedStatus;
      row.status = next;
    }
    row.open = false;
    active.delete(base);
    latest.set(base, row);
    return row;
  }

  for (const event of events) {
    const job = jobs.get(event.invocationId);
    if (!job) continue;
    onPackageEvent?.(event, job);
    job.lastEventAt = max([job.lastEventAt, seconds(event.occurredAtMs)]);
    lastReceived.set(job.key, Math.max(lastReceived.get(job.key) || 0, event.receivedAtMs));
    if (event.derivationBlock) derivationBlocks.set(event.derivationBlock.id, event.derivationBlock);
    for (const drv of event.derivations || []) derivations.set(drv.drvPath, drv);
    for (const planned of event.matrixJobs || []) {
      const previous = plans.get(planned.id);
      plans.set(planned.id, { ...previous, ...planned, plannedAt: previous?.plannedAt ?? seconds(event.occurredAtMs), lastReceivedAt: seconds(event.receivedAtMs) });
    }
    switch (event.kind) {
      case 'invocation_start':
        if (!job.terminal) {
          job.reportedStatus = 'running'; job.statusReason = null;
          job.startedAt = seconds(event.occurredAtMs);
        }
        break;
      case 'heartbeat':
        job.heartbeatAt = max([job.heartbeatAt, seconds(Math.min(event.occurredAtMs, event.receivedAtMs))]);
        break;
      case 'invocation_finish':
        if (event.terminal === true) {
          const next = status(event.status || event.result);
          if (!TERMINAL.has(next)) {
            diagnostics.push('An invocation terminal event did not include a recognized outcome');
            break;
          }
          if (job.terminal && job.reportedStatus !== (event.status || event.result)) {
            job.reportedStatus = 'incomplete';
            job.statusReason = 'Conflicting invocation terminal events';
            diagnostics.push('Conflicting invocation terminal events');
          } else {
            job.reportedStatus = event.status || event.result;
            job.statusReason = next === 'incomplete' ? 'Reporter ended without a confirmed command outcome' : null;
          }
          job.terminal = true;
          job.finishedAt = seconds(event.occurredAtMs);
          job.durationSeconds = event.durationSeconds ?? duration(job.startedAt, job.finishedAt);
        }
        break;
      case 'phase_start': {
        const { row } = activity(event, 'phase', true); row.status = 'running';
        break;
      }
      case 'plan_summary':
        planSummary = { cached: event.current ?? 0, total: event.total };
        job.metrics.cached = planSummary.cached;
        job.planId ||= event.entityId;
        break;
      case 'phase_finish': {
        const row = stop(event, 'phase', true);
        if (row.status === 'success' && (event.labels?.importedCount || event.labels?.publishedCount))
          row.outputs = event.outputs || [];
        break;
      }
      case 'attempt_start': {
        const { row } = activity(event, 'attempt', true); row.status = 'running';
        break;
      }
      case 'attempt_finish': stop(event, 'attempt', true); break;
      case 'activity_start': {
        const { row } = activity(event, activityType(event), true);
        if (!TERMINAL.has(row.status) && row.finishedAt === null) row.status = 'running';
        break;
      }
      case 'activity_stop': stop(event, activityType(event)); break;
      case 'upload_start': {
        const { row } = activity(event, 'upload', true); row.status = 'running';
        break;
      }
      case 'upload_finish': stop(event, 'upload', true); break;
      case 'phase': {
        for (const row of byDerivation.get(event.drvPath) || []) {
          if (row.jobKey === job.key && row.open) row.phase = event.phase || event.name || null;
        }
        break;
      }
      case 'job':
      case 'activity_snapshot': {
        const drv = event.drvPath || event.entityId;
        if (drv) {
          if (event.kind === 'job') states.set(`${job.key}:${scope(event)}:${drv}`, { jobKey: job.key, state: event.status, drvPath: drv });
          const normalized = event.drvPath ? event : { ...event, drvPath: drv };
          const matching = byDerivation.get(drv)?.findLast(row => sameActivity(row, normalized) && ['build', 'download'].includes(row.kind)
            && (event.kind !== 'activity_snapshot' || event.startedAtMs === undefined || row.startedAt === null || row.startedAt === seconds(event.startedAtMs)));
          if (matching) {
            const row = matching;
            const next = status(event.status);
            if (!TERMINAL.has(row.status) || TERMINAL.has(next)) {
              row.reportedStatus = event.status || row.reportedStatus;
              row.status = next;
            }
            if (event.kind === 'activity_snapshot') {
              row.startedAt = seconds(event.startedAtMs) ?? row.startedAt;
              row.finishedAt = seconds(event.finishedAtMs) ?? row.finishedAt;
              if (event.durationSeconds !== undefined) row.durationSeconds = event.durationSeconds;
              else row.durationSeconds ??= duration(row.startedAt, row.finishedAt);
            }
            if (TERMINAL.has(row.status) || row.finishedAt !== null || event.status === 'finished') {
              row.open = false;
            }
          } else if (event.kind === 'activity_snapshot') {
            const row = activity(normalized, activityType(event), false).row;
            recovered.add(row);
            row.status = status(event.status);
            row.finishedAt = seconds(event.finishedAtMs);
            row.open = !TERMINAL.has(row.status) && row.finishedAt === null && event.status !== 'finished';
            row.durationSeconds = event.durationSeconds ?? null;
          }
        }
        break;
      }
      case 'snapshot': {
        // Each source file publishes cumulative totals. Keep its latest totals
        // independently so a nested worker cannot erase another worker's work.
        const key = `${job.key}:${scope(event)}`;
        const snapshot = snapshots.get(key) || { jobKey: job.key, metrics: {} };
        for (const [key, value] of Object.entries(event.labels || {})) if (/^(built|downloads|cached|actualBuilds|actualDownloads|imports|uploads)$/.test(key) && /^\d+$/.test(value) && Number.isSafeInteger(Number(value))) snapshot.metrics[key] = Number(value);
        snapshots.set(key, snapshot);
        if (event.current !== undefined || event.total !== undefined) job.progress = { done: event.current ?? null, expected: event.total ?? null };
        break;
      }
      case 'cache_reuse': {
        const kind = 'import';
        if (status(event.status) === 'running') activity(event, kind, true).row.status = 'running';
        else stop(event, kind, true);
        break;
      }
      case 'warning': case 'failure':
        if (event.kind === 'failure' && !summary) {
          // Keep structured evidence scoped to its invocation. Raw build logs stay on the runner.
          job.failures ??= [];
          if (job.failures.length < 50) job.failures.push({
            kind: event.labels?.sourceType || 'failure', name: event.name || null,
            drvPath: event.drvPath || null, phase: event.phase || null,
            occurredAt: seconds(event.occurredAtMs),
          });
        }
        if (event.message && diagnostics.length < 100) diagnostics.push(event.message);
        break;
      case 'queued': case 'dispatched': case 'completed': case 'blocked': {
        const id = event.labels?.groupId || event.entityId;
        const planned = plans.get(id);
        if (planned) {
          planned.schedulerStatus = event.kind === 'dispatched' ? 'running' : event.kind === 'queued' ? 'queued' : event.status || event.kind;
          if (event.kind === 'queued') planned.queuedAt = seconds(event.occurredAtMs);
        }
        break;
      }
    }
  }

  for (const job of jobs.values()) {
    const planned = plans.get(job.id);
    if (planned) {
      job.plannedAt = planned.plannedAt;
      job.queuedAt = planned.queuedAt || null;
      if (!job.needs.length) job.needs = planned.dependencies || [];
      if (!job.system) job.system = planned.system || null;
      if (!job.planId) job.planId = planned.planId || null;
      job.stage = planned.stage ?? null;
      job.runner = planned.runner || job.matrix.runner || null;
      job.consumers = planned.consumers || [];
    }
    const liveness = job.heartbeatAt ?? seconds(lastReceived.get(job.key)) ?? job.registeredAt;
    job.stale = github?.run?.status !== 'completed' && !job.terminal && liveness !== null && now / 1000 - liveness > staleAfterMs / 1000;
    job.status = job.stale ? 'stale' : status(job.reportedStatus);
    if (job.stale) job.statusReason = 'Heartbeat is stale; no terminal outcome has been received';
    const finalStates = [...states.values()].filter(state => state.jobKey === job.key);
    const activity = byJob.get(job.key) || [];
    if (!summary && finalStates.length) {
      const failed = finalStates.filter(item => status(item.state) === 'failed');
      if (failed.length) job.failedPaths = [...new Set(failed.map(item => item.drvPath))].slice(0, 50);
    }
    if (finalStates.length) {
      job.metrics.built = new Set(finalStates.filter(state => state.state === 'built').map(state => state.drvPath)).size;
      job.metrics.cached = new Set(finalStates.filter(state => state.state === 'cached').map(state => state.drvPath)).size;
    }
    const builds = activity.filter(row => row.kind === 'build' && TERMINAL.has(row.status));
    if (builds.length) job.metrics.actualBuilds = builds.filter(row => row.status === 'success' && row.reportedStatus === 'built').length;
    for (const [metric, kind] of [['downloads', 'download'], ['uploads', 'upload'], ['imports', 'import']]) {
      const rows = activity.filter(row => row.kind === kind);
      if (rows.length) job.metrics[metric] = rows.filter(row => row.status === 'success').length;
    }
    job.metrics.actualDownloads = job.metrics.downloads;
    const reported = [...snapshots.values()].filter(snapshot => snapshot.jobKey === job.key);
    for (const metric of Object.keys(job.metrics)) {
      const values = reported.map(snapshot => snapshot.metrics[metric]).filter(value => value !== undefined);
      if (values.length) job.metrics[metric] = values.reduce((a, b) => a + b, 0);
    }
    const paths = name => [...new Set(job.phases.filter(row => row.phase === name).flatMap(row => row.outputs || []))];
    job.importedPaths = paths('import_prerequisites');
    job.publishedPaths = paths('publish');
    if (job.importedPaths.length) job.metrics.imports = (job.metrics.imports ?? 0) + job.importedPaths.length;
    if (job.publishedPaths.length) job.metrics.published = job.publishedPaths.length;
    if (github) {
      job.github = (github.jobs || []).find(candidate => (job.checkRunId && candidate.checkRunId === job.checkRunId) || (job.url && candidate.url === job.url)) || null;
      job.githubStatus = githubStatus(job.github);
    }
    if (!job.terminal && github?.run?.status === 'completed') {
      job.status = 'incomplete';
      job.statusReason = 'Workflow ended without a final builder report';
    }
    for (const row of activity) {
      if (row.open && (job.terminal || job.status === 'incomplete')) row.status = 'incomplete';
      else if (row.open && job.stale) row.status = 'stale';
    }
  }

  const rows = [...jobs.values()];
  for (const [id, planned] of plans) {
    if (rows.some(job => job.id === id)) continue;
    const workflowFinished = github?.run?.status === 'completed';
    const blocked = planned.schedulerStatus === 'blocked';
    rows.push({
      id, key: `planned:${id}`, invocationId: null, attemptId: null,
      name: planned.name || id, logicalJob: id, groupId: id,
      kind: planned.kind || 'job', system: planned.system || null,
      matrix: planned.matrix || {}, needs: planned.dependencies || [], planId: planned.planId || null,
      stage: planned.stage ?? null, runner: planned.runner || null, consumers: planned.consumers || [],
      status: workflowFinished && !blocked ? 'incomplete' : status(planned.schedulerStatus || 'planned'),
      reportedStatus: planned.schedulerStatus || 'planned', stale: false, terminal: false,
      statusReason: blocked ? 'The scheduler reported that a prerequisite blocked this job.'
        : workflowFinished ? 'Workflow ended without a matching invocation report' : 'The plan announced this job. No invocation has reported yet.',
      plannedAt: planned.plannedAt, queuedAt: planned.queuedAt || null,
      startedAt: null, finishedAt: null, lastEventAt: null, heartbeatAt: null, durationSeconds: null,
      phases: [], metrics: { built: null, cached: null, actualBuilds: null, actualDownloads: null, downloads: null, imports: null, uploads: null }, progress: null,
      url: null, checkRunId: null, github: null, githubStatus: null,
    });
  }

  const byGroup = new Map(rows.filter(job => job.groupId).map(job => [job.groupId, job]));
  for (const job of rows) {
    if (!job.github && !job.checkRunId && job.consumers?.length && github?.jobs) {
      job.github = matchJob(github.jobs, { name: workerName(job), system: job.system }) || null;
      job.githubStatus = githubStatus(job.github);
      job.url ||= job.github?.url || null;
      job.checkRunId ||= job.github?.checkRunId || null;
    }
    job.handoffs = [];
    const imports = new Set(job.importedPaths);
    for (const id of job.needs) {
      const producer = byGroup.get(id);
      const outputs = producer?.publishedPaths?.filter(path => imports.has(path));
      if (outputs?.length) job.handoffs.push({ from: producer.key, outputs });
    }
  }

  const counts = { total: rows.length, planned: 0, queued: 0, running: 0, success: 0, failed: 0, cancelled: 0, blocked: 0, unknown: 0, incomplete: 0, stale: 0 };
  for (const job of rows) counts[job.status] = (counts[job.status] || 0) + 1;
  const runStatus = evidenceStatus(rows);
  const workflowStatus = githubStatus(github?.run);
  const workflowStartedAt = seconds(github?.run?.startedAt);
  const workflowFinishedAt = github?.run?.status === 'completed' ? seconds(github.run.updatedAt) : null;
  const startedAt = workflowStartedAt ?? min(rows.map(job => job.startedAt));
  const finishedAt = workflowFinishedAt ?? (!github && rows.length && rows.every(job => job.terminal) ? max(rows.map(job => job.finishedAt)) : null);
  const run = {
    id: runId, provider: 'github',
    repository: metadata.repository, repositoryId: metadata.repositoryId || null,
    workflow: metadata.workflow || null, branch: metadata.branch || null,
    commitSha: metadata.headSha || metadata.sha || null, checkoutSha: metadata.sha || null,
    baseSha: metadata.baseSha || null, pullRequest: metadata.pullRequestNumber || null, title: metadata.title || null,
    commitMessage: metadata.commitMessage || null, actor: metadata.actor || null,
    url: metadata.runUrl || null, githubRunId: metadata.runId, runAttempt: metadata.runAttempt,
    status: invocations.length ? runStatus : workflowStatus || 'queued', reportedStatus: runStatus, stale: rows.some(job => job.stale),
    invocationCount: invocations.length, planSummary, reportState: github?.reportState || null,
    telemetryStatus: !invocations.length ? (github?.run?.status === 'completed' ? 'not_reported' : 'waiting')
      : rows.every(job => job.terminal) ? 'complete' : github?.run?.status === 'completed' || rows.some(job => job.stale) ? 'incomplete' : 'receiving',
    workflowStatus, github: github ? { ...github.run, observedAtMs: github.observedAtMs } : null,
    discoveredAt: seconds(metadata.registeredAtMs),
    firstRunnerStartedAt: min((github?.jobs || []).filter(job => job.conclusion !== 'skipped').map(job => seconds(job.startedAt))),
    workflowStartedAt, workflowFinishedAt, workflowDurationSeconds: duration(workflowStartedAt, workflowFinishedAt),
    startedAt, finishedAt,
    updatedAt: max([seconds(metadata.updatedAtMs), ...invocations.map(value => seconds(value.registeredAtMs)), seconds(github?.observedAtMs), ...events.map(event => seconds(event.receivedAtMs))]),
    heartbeatAt: max(rows.map(job => job.heartbeatAt)),
    durationSeconds: duration(startedAt, finishedAt),
    counts, planId: rows.find(job => job.planId)?.planId || null,
  };
  return { schemaVersion: 1, revision: store.revision, now: now / 1000, run, jobs: rows, activities: activityRows, derivations: [...derivations.values()], derivationBlocks: [...derivationBlocks.values()], githubJobs: github?.jobs || [], diagnostics: [...new Set(diagnostics)] };
}

export function projectRuns(store, options = {}) {
  const now = options.now ?? Date.now();
  // Resolve the viewer's allowed IDs first. Only completed workflows are
  // independent of the heartbeat clock. Any late evidence evicts that run.
  const runs = store.runIds().map(id => {
    const existing = store.completedSummaries.get(id);
    if (existing) return existing;
    const { run } = projectRun(store, id, { ...options, now, summary: true });
    if (run.github?.status === 'completed') store.completedSummaries.set(id, run);
    return run;
  });
  return { schemaVersion: 1, revision: store.revision, now: now / 1000, runs };
}
